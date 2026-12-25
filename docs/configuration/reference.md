# Configuration reference

## Purpose

Provide the exhaustive field reference for the current Mezzanine configuration
schema. Use the focused configuration chapters for workflows and this page for
an exact setting, type, default, or constraint.

## Prerequisites

Read [Configuration overview](overview.md) to understand file discovery,
precedence, trust, and validation. Compare settings against the checked-in
[example configuration](../examples/config.toml) for the current release.

## Schema index

- [Files, layers, versions, and migration](#configuration-files-and-layers)
- [Offline and live changes](#offline-and-live-changes)
- [Top-level fields](#top-level-fields)
- [Persistent host](#host) and [Iroh transport](#transportiroh)
- [Runtime](#runtime), [terminal](#terminal), [keys](#keys), and [key
  presets](#key_preset-and-key_presets)
- [External editor](#external_editor)
- [Window frames](#frameswindow), [pane frames](#framespane), and [frame
  template fields](#frame-template-fields)
- [Theme selection](#theme) and [named themes](#themesname)
- [History](#history), [memory](#memory), and [issues](#issues)
- [Agents](#agents), [providers](#providersname), [model
  profiles](#model_profilesname), and [model presets](#model_presetsname)
- [Permissions](#permissions), [subagents](#subagentsname), and
  [personalities](#personalitiesname)
- [MCP servers](#mcp_serversname), [authentication](#auth),
  [instructions](#instructions), [hooks](#hooksname), [audit](#audit), and
  [extensions](#extensionsname)

## Configuration files and layers

Primary config discovery resolves `$HOME/.config/mezzanine/` directly; it does
not consult `XDG_CONFIG_HOME`. It accepts exactly one of these files there:

- `config.toml`
- `config.yaml`
- `config.yml`
- `config.json`

If no primary config exists, `mez config init` creates
`~/.config/mezzanine/config.toml` with private file permissions. `mez config
set` and `mez config unset` target the selected primary configuration by
default; if none exists, the mutation creates the default TOML file. Their
`--scope project` option targets an eligible trusted project overlay instead.
For user-scoped mutations, `--file PATH` selects an existing user configuration
file under the private configuration root. With `--scope project`, it selects
the target overlay within the trusted project. These commands persist an offline
change and report `reload_required` in JSON when a running session must reload
configuration to observe it. If multiple supported primary files exist, Mez reports a
configuration error; remove or relocate all but the intended file. See
[Configuration overview](overview.md) for mutation examples and the layer
selection workflow.

The generated TOML is a complete, uncomment-safe inventory of the public
first-launch surface. Lines prefixed with `#? ` are directly activatable: all
of those prefixes may be removed at once and the result still parses and
validates. Plain commented snippets document mutually exclusive aliases,
copy/replace examples such as command-rule arrays, or provider catalog fields
that are materialized only after authentication; they are not activation
markers.

The current config schema version is `108`. On launch, Mezzanine migrates an
older supported primary user config to the current schema before validation,
backfilling missing defaults, rewriting renamed settings, and removing settings
that no longer exist. Config files declaring a schema version newer than the
running binary supports are rejected instead of interpreted best-effort.

The v101-to-v102 migration advances schema authority without changing authored
`terminal.agent_log_timestamps` choices or adjacent terminal settings. It does
not write an enablement value when omitted, including in inline TOML tables.

The v102-to-v103 migration advances only schema authority, preserving every
authored `terminal.agent_log_timestamp_format`, enablement choice and neighboring
setting in all formats. Absent formats inherit `%H:%M:%S` without changing enablement.

The v103-to-v104 migration preserves authored `agents.compaction_mode` in all
formats. Absence inherits `summary`; migration does not materialize a choice or
normalize invalid authored values.

The v104-to-v105 migration advances only the schema version. An omitted
`agents.maap_repair_attempt_limit` inherits `5`.

The v106-to-v107 migration advances only the schema version. Omitted log
timestamp settings inherit the new `true` default. An existing `false`,
including one written by an older generated configuration, remains an opt-out.
Authored formats and neighboring settings are unchanged.

The v94-to-v95 primary-config migration removes retired
`agent_transcript_peer_receiver_fg` and `agent_transcript_peer_receiver_bg`
slots from active and named theme color tables. It materializes
`agents.subagent_name_mode = "nonhuman"` only when absent and preserves every
authored mode value for current-schema validation.

The v95-to-v96 migration promotes backend-specific environment whitelists to
`permissions.env_whitelist`, preferring an authored shared list, then Bubblewrap,
then Seatbelt; it removes the backend-specific settings. The v96-to-v97
migration advances the version without materializing expanded omitted defaults
or changing authored lists. The v97-to-v98 migration removes
`host.recover_on_start` while preserving other host settings.
The v98-to-v99 migration advances only the version, leaving discovery policy
absent/default-off and preserving authored action allowlists.
The v99-to-v100 migration renames `agents.subagent_name_mode` to
`agents.name_mode`, preferring an authored new key and removing the old key.
It preserves authored naming values in TOML (including inline tables), JSON and YAML.
The v100-to-v101 migration maps exact `agents.name_mode = "nonhuman"` to
`machine`, leaving omission, other authored values/types and unrelated settings
unchanged. Project overlays are not migrated: update retired `nonhuman` values
to `machine` or another supported category when advancing their schema version.

Project overlays can use `.mezzanine/config.toml`, `.mezzanine/config.yaml`,
`.mezzanine/config.yml`, or `.mezzanine/config.json` under a project directory.
Only one supported overlay file may exist in a directory; multiple files are a
configuration error. Existing overlays must declare the current schema version;
they are not migrated on load. When `mez config set --scope project` creates or
updates an eligible overlay, it writes the current version for that managed
file. The project root is the nearest ancestor of the pane working directory
with a `.git` directory or file; otherwise the pane working directory is used.

Configuration is conservative:

- Unknown top-level keys are rejected unless placed under `extensions`.
- The `session` table is no longer supported. Session attachment, detach, and
  snapshot behavior is controlled by the session CLI and in-session commands,
  rather than configuration fields.
- `session.default_command` is removed by the v1-to-v2 primary-config
  migration and rejected if it still appears in a current-schema layer; pass
  pane commands explicitly when creating windows or panes.
- The `shell`, `layout`, `message_protocol`, `control`, and `snapshots` tables
  are removed by the v15-to-v16 primary-config migration and rejected in a
  current-schema layer. Their behavior is runtime-owned; the pane shell is
  resolved from `$SHELL` or `/bin/sh`.
- `history.search_mode`, the former memory storage-path and automatic-injection
  settings, and `issues.storage` are also removed by that migration and
  rejected in current-schema layers. Their storage and retrieval behavior is
  runtime-owned.
- `agents.implementation_pressure_after_shell_actions` is removed by the
  v19-to-v20 primary-config migration and rejected in current-schema layers;
  model-facing action-pressure prompts are no longer part of runtime policy.
- `frames.window.pills.<name>.style` is removed by the v91-to-v92
  primary-config migration. Window pills retain their semantic rendering and
  may still set explicit `foreground` and `background` palette names; pane-pill
  `style` remains supported.
- Do not store secret material in config. Validation rejects secret-named paths
  in project overlays and `auth`, plus credential-like inline MCP environment
  and header entries; use `mez auth` and credential stores instead.
- Live mutation accepts scalar strings, integers, booleans, and string arrays
  for supported paths.

If you are new to Mezzanine, you usually do not need the full schema on first
run. Start with `mez config init`, `mez config get`, and `mez config validate`,
then return to the schema reference when customizing behavior in detail.

## Offline and live changes

The process CLI (`mez config get|layers|set|unset`) loads disk configuration for
its working directory. It neither reads an attached session's live overrides
nor applies offline edits to that session. In the session command prompt, use
`show-options [PATH]` for effective values, source layers, and live-mutability
diagnostics; `add-options` lists supported mutation paths and value formats.
For example, `set-option terminal.zen_mode true` changes only the live session.
Live overrides outrank disk layers and may continue to shadow persisted edits.

The [control endpoint](../reference-manual/protocols/control-json-rpc.md)
provides `config/get`, `config/set`, `config/unset`, and `config/reload` for a
selected running session, including explicit persistence targets. Do not
confuse `config/reload` with a `mez config reload` subcommand: the latter does
not exist. Reload is not a daemon restart: runtime worker sizing and remote
transport policy require restart, action catalogs remain frozen for existing
agent conversations, and turn timeouts are snapshotted for each new turn.

Mutation paths use ASCII `[A-Za-z0-9_-]` segments separated by dots. Set values
are strings, integers, booleans, or string arrays, not tables, objects, or null.
Most paths have at most three segments; named frame-pill leaves, MCP external
capability leaves, and provider-model leaves are explicit deeper exceptions.
Command-rule array entries and nested option maps are not scalar mutation
targets; use typed management commands or edit and validate the file. Removing
a setting exposes the applicable lower-precedence value, not necessarily the
built-in default. The agent `config_change` action's `reset` is an alias for
removing the explicit setting, not a separate CLI subcommand.


## Full configuration schema

The tables below list the supported fields, first-launch defaults where
applicable, built-in provider catalog values, and concise descriptions.
`omitted` means the field is valid but not written by the first-launch config.
For a TOML primary configuration, provider connections, model profiles, and
model presets are materialized only after successful authentication for that
built-in provider. YAML and JSON primary configurations are not rewritten by
authentication. Dynamic maps are otherwise empty unless a default entry is
shown.

### search

Only the primary user can define or select a search profile. Search is separate
from inference providers and models. If `search.default_profile` is absent,
Mezzanine selects the reserved, credential-free `duckduckgo` profile. The
v107-to-v108 migration writes that selector only when it is missing.

Profiles live under `search.profiles.<name>`. Names start with a lowercase ASCII
letter and contain at most 64 lowercase ASCII letters, digits, underscores, or
hyphens.

| Backend | Accepted explicit option | Result ceiling |
| --- | --- | --- |
| `duckduckgo` | None | 50 |
| `brave` | `options.mode = "web"` | 20 |
| `tavily` | `options.search_depth = "basic"` | 20 |
| `exa` | `options.search_type = "neural"` | 10 |
| `serpapi` | `options.engine = "google"` | 10 |

These are Mezzanine limits for one exchange, not vendor limits. The positive
integer fields are `max_results` (default 10), `transport_bytes` (default and
maximum 1 MiB), `normalized_bytes` (default 256 KiB for DuckDuckGo and 32 KiB
for paid profiles; maximum 256 KiB), and `timeout_ms` (default and maximum
30,000 ms). Paid profiles require `credential_ref = "search-auth:NAME"` or
`"env:VARIABLE"`; DuckDuckGo forbids a reference. Do not put tokens in config
or CLI arguments.

Use `mez config search list`, `show [NAME]`, `add NAME --backend BACKEND`,
`update NAME --backend BACKEND`, `remove NAME`, or `use NAME`. See `--help` for
credential-reference and limit flags. `update` replaces the whole definition;
`use` changes only the selector. Select another profile before removing the
current one. The built-in profile cannot be removed or replaced. `list` and
`show` report local credential state, not secret values or remote key health.
An explicit environment reference is reported as unchecked.

Inspection, no-op edits, and refused edits leave the config file unchanged.
A successful edit can also publish a pending schema migration. If another
Mezzanine writer changes the same file before publication, rerun the command
against the updated file. These commands edit the file on disk; a running
session sees the new selection after a successful configuration reload.

Only the built-in DuckDuckGo profile is executable in this build. Selecting a
named profile does not activate it: search fails before any request is sent
and does not fall back. A successful change of search selection applies to new
searches; a pending approval cannot be used to send its search to the new
profile. Submit a new search if the old plan is no longer current. Paid adapters
are not enabled by this configuration support.

### Top-level fields

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `version` | integer | `108` | Config schema version. Do not change this. |
| `host` | table | see below | Disabled-by-default persistent host, recovery, and durable-lease policy. |
| `runtime` | table | see below | Process runtime settings. |
| `terminal` | table | see below | Terminal compatibility and presentation. |
| `external_editor` | table | see below | Primary-user blocking terminal-editor command candidates. |
| `keys` | table | see below | Prefix and direct key bindings. |
| `key_preset` | table | see below | Active key-assignment preset. |
| `key_presets` | map | `{}` | User-defined key-assignment presets. |
| `frames` | table | see below | Window and pane frame templates. |
| `theme` | table | see below | Active theme aliases and colors. |
| `themes` | map | `{}` | User-defined named themes. |
| `history` | table | see below | Per-pane history buffering. |
| `memory` | table | see below | Persistent memory availability, search, and retention defaults; not automatic prompt injection. |
| `issues` | table | see below | Local project issue tracking storage and availability. |
| `skills` | table | omitted | Primary-user discovery policy; absent means default-off, not a global veto. |
| `agents` | table | see below | Agent defaults and limits. |
| `model_profiles` | map | omitted on first launch; built-in catalog shown below | Model profile definitions. |
| `model_presets` | map | omitted on first launch; built-in catalog shown below | Named default and automatic-sizing model-profile selections. |
| `permissions` | table | see below | Approval, command, and authority policy. |
| `transport` | table | see below | Primary-user-only, disabled-by-default remote transport policy. |
| `providers` | map | omitted on first launch; built-in catalog shown below | Provider connection profiles. |
| `subagents` | map | `{}` | Named subagent profiles. |
| `personalities` | map | `{}` | User-defined agent personalities. |
| `mcp_servers` | map | `{}` | MCP server definitions. |
| `auth` | table | see below | Auth metadata paths and profile names. |
| `instructions` | table | see below | Project instruction discovery. |
| `hooks` | map | `{}` | Lifecycle and command hooks. |
| `audit` | table | see below | Security audit logging. |
| `extensions` | map | `{}` | Implementation-specific extension data. |

### Skill discovery policy

`skills.discovery` and `skills.overrides.<name>.discovery` are optional booleans.
An explicit global false is a kill switch. Otherwise precedence is per-name
operator override, winning `SKILL.md` frontmatter, global policy, then false.
Trust and source precedence are resolved first; a shadowed document cannot opt
in its winner. Project overlays and model-authored config changes cannot alter
this primary-user policy. Unknown configured names are inert with human
diagnostics. Use direct user config set/unset for these leaves; removing a leaf
restores absence. Policy alone does not expose skill actions: explicitly include
both `request_skills` and `call_skill` in `agents.enabled_actions`, then create a
new conversation with eligible winning metadata. Defaults omit the pair. Existing
captured surfaces do not widen after opt-in; live revocation rejects subsequent
loads. Discovery returns metadata only and loading requires a current-turn receipt.

Shell discovery, pane layout, local messaging, and snapshot storage are runtime
behavior rather than configurable schema tables. Use the relevant task and
reference pages to inspect those live facilities.

### `host`

Schema 73 declares the persistent multi-session host and durable-lease policy.
The host remains disabled until explicitly started or enabled, and local use
does not require Iroh pairing.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `host.enabled` | boolean | `false` | Enable persistent-host startup policy. |
| `host.auto_start_local` | boolean | `true` | Allow ordinary local commands to start the host when `host.enabled` is true. |
| `host.max_sessions` | integer | `64` | Maximum durable session assignments; must be positive. |
| `host.max_live_sessions` | integer | `16` | Maximum concurrently live session runtimes; must be positive. |
| `host.shutdown_timeout_ms` | integer | `10000` | Bounded graceful host shutdown interval; must be positive. |
| `host.checkpoint_interval_seconds` | integer | `300` | Periodic checkpoint interval; must be positive. |
| `host.default_session_policy` | string | `"most_recent_attachable"` | Existing-session default selection policy: `most_recent_attachable` or `none`. |
| `host.leases.default_ttl_seconds` | integer | `0` | Default lease lifetime; `0` means no automatic expiry. |
| `host.leases.failed_retention_seconds` | integer | `604800` | Retention for failed lease records before GC eligibility. |
| `host.leases.released_retention_seconds` | integer | `604800` | Retention for released lease records before GC eligibility. |
| `host.leases.max_per_remote_client` | integer | `8` | Default per-principal lease quota; must be positive. |

### `transport.iroh`

This primary-user-only table is conservative and disabled by default. Project
overlays and model-authored configuration changes cannot enable or retarget it.
Unix sockets remain the default control and recovery transport. Network policy
changes require a daemon restart.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `transport.iroh.enabled` | boolean | `false` | Start the inbound Iroh listener; this does not gate explicit outbound targets. |
| `transport.iroh.outbound_enabled` | boolean | `true` | Permit explicit `--iroh-invite-file` and `--iroh-profile` connections; set false for an administrator-controlled outbound opt-out. |
| `transport.iroh.bind_port` | integer | `0` | Server direct-transport port. `0` is ephemeral; configure 1 through 65535 for restart-stable direct invitations. |
| `transport.iroh.identity` | string | `"host"` | Declare host-scoped identity ownership. `per_session` remains a validated compatibility mode for direct session endpoints. |
| `transport.iroh.address_lookup` | string | `"disabled"` | Endpoint-address lookup policy. |
| `transport.iroh.address_lookup_domain` | string | `""` | Explicit lookup domain when lookup policy requires one. |
| `transport.iroh.relay_mode` | string | `"disabled"` | Relay policy; relay use is independent from direct connectivity. |
| `transport.iroh.relay_urls` | string array | `[]` | Explicit relay URLs. |
| `transport.iroh.direct_connections` | boolean | `true` | Permit direct peer connections. |
| `transport.iroh.port_mapping` | boolean | `false` | Permit automatic port mapping. |
| `transport.iroh.proxy_from_env` | boolean | `false` | Inherit supported proxy settings from the process environment. |
| `transport.iroh.system_ca_store` | boolean | `false` | Use the system CA store for applicable HTTPS infrastructure. |
| `transport.iroh.invitation_ttl_seconds` | integer | `600` | Default invitation lifetime; valid values are 30 through 86400 seconds. |
| `transport.iroh.max_connections` | integer | `16` | Maximum remote connections; valid values are 1 through 1024. |
| `transport.iroh.max_streams_per_connection` | integer | `1` | Fixed v1 limit for the single client-opened bidirectional control stream; the only valid value is 1. |
| `transport.iroh.setup_timeout_ms` | integer | `10000` | Bounded connection setup timeout and total persistent-client transport-shutdown budget. Shutdown uses one shared deadline rather than one timeout per bridge, worker, or endpoint. |
| `transport.iroh.idle_timeout_ms` | integer | `300000` | QUIC liveness timeout for an unresponsive peer. Mezzanine sends transport keepalive probes at one third of this interval, so an application-idle but healthy persistent attach remains connected. |
| `transport.iroh.compression_codecs` | string array | `["zstd", "lz4", "none"]` | Unique application-frame codec policy. Streaming codecs are negotiated before non-streaming codecs, preserving configured order within each class. Valid entries are `zstd-stream`, `lz4-stream`, `zstd`, `lz4`, and `none`; one through five entries are required. Streaming variants are opt-in. |
| `transport.iroh.compression_min_bytes` | integer | `512` | Complete v2 frames below this decoded size use an identity envelope. Stateful v3 codecs process every frame to preserve synchronized history. Valid values are 0 through 1048576. |
| `transport.iroh.compression_zstd_level` | integer | `3` | Zstandard level for eligible v2 frames and the v3 Zstandard stream. Valid values are -5 through 22. |

#### `transport.iroh.x11`

Schema v80 adds a separate restart-required host policy for X11 forwarding.
The table is primary-user-only and forwarding remains disabled unless the host
policy and an authenticated Iroh primary attach both opt in. Unix and observer
attachments cannot activate it.

Reloading this table updates configured values but does not change any live
session proxy. A session runtime's `remote/status` response reports both
`x11.applied` and `x11.configured`; `x11.enabled` describes live enforcement,
and `x11.restart_pending` is true until a daemon restart applies the new policy.
The persistent-host front door's `remote/status` response reports only host
Iroh enablement and endpoint identity, not session X11 policy or counters.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `transport.iroh.x11.enabled` | boolean | `false` | Prepare session-local X11 proxying for explicit authenticated Iroh primary requests. |
| `transport.iroh.x11.allow_trusted` | boolean | `false` | Permit a client to explicitly request trusted X11 credentials. Untrusted forwarding never falls back to this mode. |
| `transport.iroh.x11.max_connections_per_route` | integer | `16` | Maximum setup-pending and active X11 connections for one route; valid values are 1 through 1024. |
| `transport.iroh.x11.setup_timeout_ms` | integer | `5000` | Deadline for one bounded X11 setup exchange; valid values are 100 through 120000 milliseconds. |

X11 uses SSH-style socket forwarding rather than a new Iroh ALPN. Each remote X
socket is carried on one server-opened bidirectional stream after a fixed raw
route preface. The real local X cookie, local display target, and local
authority path remain client-local. With codec `none`, post-preface X11 bytes
remain raw. Version-2 and version-3 codecs carry them in bounded independent or
streaming records with fresh state for each stream direction; the setup packet
is an identity/reset record. X11 traffic uses neither Mezzanine JSON,
Content-Length, nor event framing. Detach, revocation, takeover, transport
loss, and shutdown invalidate the old route and its streams. Session proxies
scan the full arithmetic-safe unprivileged TCP display range, skip occupied
loopback ports, and report a capacity conflict only when that range is
exhausted. Reattach retains the remote `DISPLAY` and `XAUTHORITY` paths while
rotating route credentials.

Normal direct CLI sessions (`mez` and `mez serve`) apply a live override that
disables inbound Iroh, even when disk configuration enables it with
`identity = "per_session"` or `"host"`. They retain Unix control; choosing
`per_session` does not expose a remote listener through these commands. Use
`mez host serve` with `identity = "host"` for the supported remote workflow.
The lower-level per-session endpoint implementation and its legacy key storage
are not a direct CLI startup option. Failure to bind an enabled persistent-host
endpoint is a startup error, not an automatic Unix-only fallback. The endpoint
applies the selected lookup, relay, direct-IP, port
mapping, proxy, and CA policies to both listening and explicit clients. It
advertises the configured compression ALPNs in order, accepts one client-opened
control stream per connection, and bounds setup, idle, connection, frame, and
shutdown work.

Schema v71 also defines the ordered application-layer compression policy used
by version 2 Iroh framing. This is compression of complete Mezzanine frames,
not an Iroh or QUIC transport feature. `zstd` maps to
`mezzanine/transport/2/zstd`, `lz4` maps to
`mezzanine/transport/2/lz4`, and `none` retains the unchanged
`mezzanine/transport/1` bytes. Clients try configured codecs in order only
before opening a stream; no fallback occurs after initialization data may have
been written. The selected codec then applies to eligible control and event
frames for that connection. Setting `compression_codecs = ["none"]` is the
restart-required compatibility and rollback policy.

Schema v75 adds opt-in `zstd-stream` and `lz4-stream`, mapped to
`mezzanine/transport/3/zstd-stream` and
`mezzanine/transport/3/lz4-stream`. Each direction and event stream owns fresh,
bounded 64 KiB history. Initialization frames and event prefaces remain raw;
subsequent compact records are flushed after every logical frame. Sensitive
credential and clipboard records reset history before and after their payload.
Existing configurations retain their codec ordering during migration, so the
default continues to use only the v2 and v1 variants.

The reproducible release benchmark (`just iroh-compression-bench`) confirms the
512-byte threshold avoids codec work for interactive small frames and that zstd
level 3 provides the strongest measured bandwidth reduction while LZ4 provides
the lower-CPU alternative. Keep these defaults unless a comparable release-mode
run of the checked-in fixtures contradicts the documented budgets in the Iroh
operations guide.

Running `mez remote status` through local Unix control reports the persistent
host endpoint identity when Iroh is enabled. The private endpoint key, client
endpoint key, protected profiles, device credentials, and trust database are
not configuration fields and must not be edited directly. See [Remote pairing
and recovery](../safety-and-trust/remote-pairing-and-recovery.md).

Valid route shapes are direct-only, custom-relay-required, or controlled
direct-plus-custom-relay. Disabling direct connections while relays are
disabled is rejected. Custom relay URLs require printable HTTPS values; a
custom lookup domain is valid only with `custom_dns`. Public relay and n0 DNS
policies are development options until production service ownership and release
gates are approved. Local `remote/status` and `show-metrics` expose aggregate
listener, setup, connection, shutdown, and path diagnostics without credentials
or unnecessary peer addresses. See [Iroh production operations and
rollout](../operations/iroh-production-operations-and-rollout.md).

### `runtime`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `runtime.cpu_count` | integer | `2` | Tokio worker threads available to daemon and foreground services; must be positive. |

Changing worker sizing requires a process restart; configuration reload does
not resize the existing Tokio runtime.

### `terminal`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `terminal.profile` | string | `"xterm-compatible"` | Terminal compatibility profile. `xterm-compatible` is Mezzanine's bounded implemented subset, not a full xterm-emulator claim; supported profiles include `xterm-compatible` and `dumb`. |
| `terminal.term` | string | `"xterm-256color"` | `TERM` value exposed to panes. |
| `terminal.pane_spawn_directory` | string | `"home"` | Directory policy for newly created panes: `home` or `same-directory`. |
| `terminal.pane_spawn_view` | string | `"shell"` | Initial pane surface: `shell` or `agent`. |
| `terminal.true_color` | boolean | `true` | Enable true-color presentation where supported. |
| `terminal.mouse` | boolean | `true` | Enable mouse reporting, selection, scrolling, UI clicks, and explicit visible alternate-screen selection when pane applications have not captured mouse input. |
| `terminal.bracketed_paste` | boolean | `true` | Enable bracketed paste handling. |
| `terminal.clipboard` | string | `"external"` | Pane-originated OSC 52 write policy: `external` stores internally then attempts a best-effort host copy, `internal` stores only in the internal `osc52` buffer, and `disabled` rejects the write. Clipboard queries are not answered. |
| `terminal.clipboard_copy_command` | string or string array | omitted | Local host copy command; receives content on stdin. For negotiated Iroh primary attachments, this command is selected and executed on the attaching client machine, never supplied by the server. |
| `terminal.clipboard_paste_command` | string or string array | omitted | Host paste command; writes content to stdout. |
| `terminal.clipboard_read_timeout_ms` | integer | `250` | Maximum time to wait for a host clipboard helper to return pasted content; must be positive. |
| `terminal.clipboard_read_max_bytes` | integer | `1048576` | Maximum bytes accepted from a host clipboard read; must be positive. |
| `terminal.alternate_screen` | boolean | `true` | Support alternate-screen applications. |
| `terminal.focus_events` | boolean | `true` | Enable focus event reporting when supported. |
| `terminal.nested_multiplexer` | string | `"auto"` | Nested multiplexer handling mode. |
| `terminal.passthrough` | boolean | `false` | Allow broader terminal passthrough behavior when configured. |
| `terminal.emoji_width` | string | `"wide"` | Emoji status-glyph width policy: `wide` for explicit two-cell emoji-presentation sequences, `narrow` for one-cell text fallback terminals. |
| `terminal.zen_mode` | boolean | `false` | Hide passive Mezzanine group, window, and pane bars and pills while retaining pane divider lines. This live, session-wide presentation setting preserves the underlying `frames.*` configuration so disabling zen mode restores the currently configured chrome. |
| `terminal.reduced_motion` | boolean | `false` | Disable optional frame/status animations. |
| `terminal.zen_focus_label_duration_ms` | integer | `1000` | Zen focus identity lifetime, 0–60000 milliseconds; zero disables and clears labels. Positive changes affect future labels only. Fixed pane top-left, window bottom-left and group top-left overlays preserve geometry and provider suppression. Records are primary-local; observers share the source deadline. |
| `terminal.streaming_output` | boolean | `true` | Render provisional provider output incrementally. Reduced-motion mode overrides this setting and suppresses provisional rendering; final validated output is still rendered normally. This does not control provider transport streaming. |
| `terminal.enhanced_keyboard_reporting` | boolean | `false` | Opt in to enhanced keyboard reporting while a Mez-owned readline prompt owns input on the primary client. Ordinary process panes, observers, and modal display overlays do not activate it. |
| `terminal.completion_attention_flashing` | boolean | `true` | Whether completion-attention title pills alternate their attention color. |
| `terminal.resize_debounce_ms` | integer | `200` | Milliseconds to debounce terminal resize redraws and the single full redraw after a changed pane-divider drag is released. During a drag, Mez blanks the acting client's window body and sends rate-limited live-divider updates while retaining outer session chrome; release restarts the debounce period. |
| `terminal.render_rate_limit_fps` | integer | `30` | Maximum burst render frames per second for attached terminals and remote pushed-render streams; `0` disables render rate limiting. |
| `terminal.shell_output_preview_lines` | integer | `5` | Maximum visual rows shown for each transient shell-command output preview after grapheme-safe wrapping at the current pane width; must be positive. Long unbroken output is hard-wrapped before the newest-row tail is selected. |
| `terminal.agent_wrap_column_cap` | integer | `120` | Maximum display-cell width for structured agent log and transcript rows, including status, error, diagnostic, action, result, and structured replay-fallback rows; must be positive. Continuations repeat the agent gutter, and unbroken ordinary log tokens split at grapheme boundaries. Retained legacy ANSI-only bytes are not rewrapped to this configured cap; they replay byte-for-byte and may instead wrap at the physical pane width. |
| `terminal.agent_log_timestamps` | boolean | `true` | Display captured UTC occurrence time once per proven structured log entry. Set `false` to opt out. The selected fixed-width format plus one separator sits left of the two-cell gutter. Continuations/unknown times are blank. The whole margin is suppressed below `format width + 13` capped cells (21 by default). Legacy timestamps are coarse persistence evidence, not occurrence/execution proof. Content copy/search/capture/export/model bytes remain undecorated; visual frames retain decoration. No timezone knob. |
| `terminal.agent_log_timestamp_format` | string | `"%H:%M:%S"` | Bounded UTC clock format: printable ASCII literals plus `%H` (00–23), `%M` (00–59), `%S` (00–59) and `%%` (literal percent), 1–32 decoded cells and at most 64 source bytes. Examples: `%H:%M` (5 cells), `[%S-%M-%H]` (10 cells). Not arbitrary chrono/strftime: dates, fractions, locale, flags, widths, unknown/dangling directives, non-ASCII and controls reject before mutation. Literal-only formats are valid but unavailable/cropped instants blank every cell. Format-only changes preserve enablement. Same-size/equal-width changes reproject retained instants; open copy snapshots retain old rows/maps until reopened. |
| `terminal.cursor_style` | string | `"block"` | Cursor style: `block`, `underline`, or `bar`. |
| `terminal.cursor_blink` | boolean | `false` | Whether Mezzanine-rendered cursors blink. |
| `terminal.cursor_blink_interval_ms` | integer | `500` | Full blink cycle length in milliseconds. |

An Iroh primary that negotiates event-stream v2 and the explicit
`client_clipboard_write` capability also routes completed copy-mode and mouse
text selections to the attaching machine's clipboard. The server updates its
internal paste buffer, and while a client clipboard route is active it
suppresses its own server-host clipboard commands instead of delivering the
copy twice. Client writes are best-effort, bounded to 8 MiB, and use only the
attaching client's
local clipboard command configuration. Observers, Unix attachments, legacy v1
peers, headless clients without a working clipboard provider, and
capability-disabled sessions retain existing behavior. Clipboard reads and
remote paste are not part of this feature. When no copy command is configured,
WSL clients first use Windows PowerShell with explicit UTF-8 stdin decoding to
write the Windows host clipboard before trying Linux display-server helpers.

The historical `terminal.nested_muxxer` spelling is accepted as a version 1
migration alias and is rewritten to `terminal.nested_multiplexer` before layer
composition.

### `external_editor`

External editing is opt-in: ordinary agent prompts remain in Mez's in-pane
entry area until the effective `edit_prompt` prefix binding is invoked. Editor
commands are structured argv arrays and are never parsed by a shell.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `external_editor.command` | string array | `["editor", "{file}"]` | Preferred blocking terminal editor. `{file}` may appear zero or one time; when omitted, Mez appends the private draft path. |
| `external_editor.fallback` | array of string arrays | `[["vim", "{file}"], ["nano", "{file}"], ["vi", "{file}"]]` | Ordered candidates tried only when lookup or spawn of an earlier candidate fails. |

Candidates must contain a non-empty executable and string arguments, with no
NUL bytes or unsupported brace interpolation. A started editor that exits
nonzero fails that edit session; Mez does not silently launch a fallback.
Project overlays cannot change this host execution setting.

### `keys`

The prefix key table remains available for actions whose direct fields are
omitted. Setting a direct action field replaces that action's built-in prefix
binding; setting it to `null` disables both paths. `list-keys` shows only the
effective result.

Explicit null bindings require JSON or YAML: TOML has no null value, and the
scalar `mez config set` interface does not accept null. Removing a field with
`mez config unset` restores inheritance; it does not disable the binding.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `keys.escape` | string | `"C-a"` | Prefix key. |
| `keys.edit_prompt` | string or null | `"e"` | Prefix suffix for external agent-prompt editing. `null` disables it; it must not collide with another prefix action or command binding. |
| `keys.split_vertical` | string or null | omitted | Direct vertical split key. When set, it replaces `Ctrl+A %`; `null` disables both bindings. |
| `keys.split_horizontal` | string or null | omitted | Direct horizontal split key. When set, it replaces `Ctrl+A "`; `null` disables both bindings. |
| `keys.new_window` | string or null | omitted | Direct new-window key. When set, it replaces `Ctrl+A c`; `null` disables both bindings. |
| `keys.new_group` | string or null | omitted | Direct new-group key. When set, it replaces `Ctrl+A C`; `null` disables both bindings. |
| `keys.agent_shell` | string or null | omitted | Direct agent-shell key. When set, it replaces `Ctrl+A a`; `null` disables both bindings. |
| `keys.focus_up` | string or null | omitted | Direct focus-up key. When set, it replaces `Ctrl+A Up`; `null` disables both bindings. |
| `keys.focus_down` | string or null | omitted | Direct focus-down key. When set, it replaces `Ctrl+A Down`; `null` disables both bindings. |
| `keys.focus_left` | string or null | omitted | Direct focus-left key. When set, it replaces `Ctrl+A Left`; `null` disables both bindings. |
| `keys.focus_right` | string or null | omitted | Direct focus-right key. When set, it replaces `Ctrl+A Right`; `null` disables both bindings. |
| `keys.focus_previous_window` | string or null | omitted | Direct previous-window key. When set, it replaces `Ctrl+A p`; `null` disables both bindings. |
| `keys.focus_next_window` | string or null | omitted | Direct next-window key. When set, it replaces `Ctrl+A n`; `null` disables both bindings. |
| `keys.focus_previous_group` | string or null | omitted | Direct previous-group key. When set, it replaces `Ctrl+A (`; `null` disables both bindings. |
| `keys.focus_next_group` | string or null | omitted | Direct next-group key. When set, it replaces `Ctrl+A )`; `null` disables both bindings. |
| `keys.command_bindings` | map | `{}` | User-defined key to Mezzanine command bindings. |

### `key_preset` and `key_presets`

`key_preset.active` selects a built-in or configured key-assignment preset.
The generated default is `default`, which preserves the prefix-only bindings.
The built-in `simple` preset keeps `C-a` as the prefix and replaces the
corresponding prefix actions with the direct bindings documented by
`list-key-presets`.

Configured presets live under `key_presets.<name>` and accept the same fields
as `keys`. Omitted fields inherit the `default` preset; `null` explicitly
disables an optional binding, including the `edit_prompt` prefix suffix.
`set-key-preset <name>` materializes the
selected preset into `keys`, reconciles `keys.command_bindings`, applies it to
the live session, and persists it to the primary config. Later `bind-key`,
`unbind-key`, or `keys.*` changes remain explicit low-level overrides.

### `frames.window`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `frames.window.enabled` | boolean | `true` | Render the window frame/status bar. |
| `frames.window.position` | string | `"bottom"` | `top`, `bottom`, or `border`. |
| `frames.window.template` | string | `"#{window.list}"` | Left/main window frame template. |
| `frames.window.right_status` | string | `"#{iroh.status} #{pane.pwd} #{button:-|terminal|split-window -h} #{button:+|terminal|split-window} #{button:□|terminal|new-window} #{button:⊕|terminal|new-group} #{button:λ|terminal|agent-shell} #{system.uptime} #{datetime.local}"` | Right-aligned status and command buttons; the built-in `pane.pwd` display is home-relative when possible and collapses deep paths to the last three segments. |
| `frames.window.pills` | table | `{}` | Named command-backed status pills referenced from `frames.window.right_status` as `#{pill.<name>}`. |
| `frames.window.style` | string | `"default"` | Frame text style: `default`, `bold`, `underline`, or `inverse`. |
| `frames.window.visible_fields` | string array | `[...]` | Allowed template fields for window frames. |

Default `frames.window.visible_fields`:

```toml
["window.list", "window.index", "window.name", "window.id", "pane.index", "pane.title", "pane.id", "window.pane_count", "window.buttons", "pane.pwd", "system.uptime", "datetime.local", "iroh.status"]
```

`#{iroh.status}` is a client-local, non-clickable status pill. Current Iroh
clients render `up` while connected and can render `dn` in a retained view
after disconnection. Connection quality is conveyed by the matching Iroh theme
color pair, not a textual quality label; use `show-iroh-status` for readable
quality diagnostics. Unix-socket and never-Iroh clients omit it. It is included
by the generated default, but custom right-status templates must reference it
explicitly. The [protocol reference](../reference-manual/protocols/control-json-rpc.md)
describes the current difference from SPEC's textual-label contract.

Command-backed status pills are configured under `frames.window.pills.<name>`
and render only when the active right-status template references
`#{pill.<name>}`. A pill definition requires `command` and `interval_seconds`;
it may also set `label`, `initial`, `timeout_ms`, `empty_behavior`,
`error_behavior`, `max_output_chars`, `foreground`, and `background`.
Color values are names in the resolved active theme palette, including
`theme.aliases`; raw hex colors are rejected at pill paths, so define an alias
for a fixed color. Each channel is independent and an omitted channel retains
the existing window-pill rendition. Command output uses stdout, is trimmed to
the first line, is bounded by `max_output_chars`, and is cached between refresh
intervals. Empty
output behavior is `hide`, `show_empty`, or `keep_previous`; error behavior is
`hide`, `show_error`, or `keep_previous`. Configured pills whose names are not
present in `frames.window.right_status` are not executed. Color and active-theme
changes repaint cached text without refreshing the command. Built-in
`system.uptime`, `datetime.local`, `pane.pwd`, and `iroh.status` fields retain
their dedicated theme behavior.

```toml
[frames.window.pills.cpu]
label = "CPU"
command = "printf '%s\\n' '42%'"
interval_seconds = 1
timeout_ms = 750
empty_behavior = "hide"
error_behavior = "keep_previous"
max_output_chars = 32
foreground = "container_foreground"
background = "container"
```

### `frames.pane`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `frames.pane.enabled` | boolean | `true` | Render pane frame or border metadata. |
| `frames.pane.position` | string | `"border"` | `top`, `bottom`, or `border`. |
| `frames.pane.template` | string | `"#{pane.index} #{pane.title}"` | Pane frame template. Pill padding is added by the renderer. |
| `frames.pane.status_preset` | string | `"standard"` | Typed pane-status composition expanded before explicit pane overrides. Values: `standard`, `minimal`, `agent-focused`, or `full-controls`. |
| `frames.pane.left_status` | string | `"#{pane.progress}"` | Status rail rendered immediately after the pane title. An empty string disables it. |
| `frames.pane.right_status` | string | see example config | Right-aligned ordered built-in or named status pills. An empty string disables it. |
| `frames.pane.overflow` | string | `"menu"` | Narrow-pane policy: `compact` uses compact forms then hides, `hide` removes whole low-priority pills, and `menu` uses compact forms then exposes omitted items through `pane-settings`. |
| `frames.pane.title_min_width` | integer | `8` | Minimum terminal-cell budget reserved for the pane title when status items compete for a row. |
| `frames.pane.pills` | table | `{}` | Named built-in or pane command-provider definitions referenced from either rail as `#{pill.<name>}`. |
| `frames.pane.style` | string | `"default"` | Frame text style. |
| `frames.pane.visible_fields` | string array | `[...]` | Fallback fields used only when `frames.pane.template` is empty; this does not filter status rails. |

Default `frames.pane.visible_fields`:

```toml
["pane.index", "pane.title", "pane.id", "pane.status", "history.position", "agent.model", "agent.reasoning", "agent.thinking", "agent.planning", "agent.routing", "agent.latency", "agent.preset", "agent.name", "policy.mode", "agent.context_usage", "agent.status"]
```

Pane status rails accept bare built-ins such as `#{pane.id}`, `#{pane.progress}`,
`#{pane.pwd}`, `#{agent.model}`, and `#{history.position}`. The `pane.id` field
shows the stable pane identity and is available in both shell and agent views.
A named definition
requires exactly one source: `field` or `command`. Both forms may set `label`,
`format`, `compact_format`, `when`, `min_width`, `max_width`, `priority`,
`style`, `foreground`, `background`, and `on_click`. Palette names resolve
against the effective active theme, including `theme.aliases`; raw hex and
unknown names are rejected at the exact pill leaf. Semantic or automatic
`style` supplies both base channels before configured channels replace them
independently. A foreground-only active status pill keeps its animated
background, while an explicit background makes that occurrence static. Bare
pane fields retain standard colors; wrap a field in a named definition to
configure per-pill colors. Command providers additionally require `cwd =
"pane"` and support bounded `interval_seconds`, `timeout_ms`, `initial`,
`max_output_chars`, `empty_behavior`, and `error_behavior`. Supported formats
are `full`, `short`, and `percent` where the field is numeric. `when` is an
AND-combined array drawn from `agent-view`, `shell-view`, `focused`,
`unfocused`, `busy`, `idle`, `supported`, `nonempty`, and `scrollback`;
contradictory pairs are rejected. `on_click` accepts `builtin`, `none`,
`terminal:rename-pane`, `terminal:copy-mode`, or `terminal:copy-selection`
with exactly one `-t {pane}`, plus the agent controls `agent:/plan ...` and
`agent:/stop`. All other terminal and agent commands are rejected, including
host-writing, security, session, and global effects. Pane-provider `timeout_ms`
is limited to 60000.
Left and right items share one priority pool. Lower-priority items compact or
disappear first; equal priorities evict in reverse template order while retained
items keep their configured order. Fitting is Unicode display-cell aware and
never leaves a partial clickable pill. `pane-settings [-t pane]` opens the
keyboard-accessible list, including read-only and overflowed entries, without
changing pane focus. Terminal and agent actions retain the pill's stable owner
and exact effective `on_click` source, reject missing or untrusted provenance
and stale or closed occurrences, and never retarget focus. Static document
validation can validate action syntax without effective-source metadata;
runtime execution always fails closed when that metadata is unavailable.
The selected preset supplies complete typed defaults before explicitly
configured rails, overflow policy, title width, and named-pill leaves are
merged. `show-pane-status [-t pane]` is a runtime diagnostic command, not a
configuration setting.

```toml
[frames.pane.pills.model]
field = "agent.model"
label = "Model"
format = "short"
when = ["agent-view", "supported", "nonempty"]
max_width = 24
priority = 80
style = "agent-model"
foreground = "container_secondary_foreground"
background = "container"
on_click = "builtin"
```

```toml
[frames.pane.pills.branch]
command = "git branch --show-current"
cwd = "pane"
label = "Branch"
interval_seconds = 10
timeout_ms = 1000
initial = "checking"
max_output_chars = 80
empty_behavior = "hide"
error_behavior = "show_error"
style = "pane-pwd"
foreground = "container_muted_foreground"
background = "container"
on_click = "terminal:copy-mode -t {pane}"
```

Pane providers are presentation work, not general background jobs. Mez schedules
them only while referenced and condition-eligible on presented panes with frames
visible and zen mode off; overflow alone does not stop them. Work is deduplicated
across clients, limited to one in-flight refresh per exact pane context, 128
pending refreshes, 256 retained states, and four concurrent processes. Pane
close, CWD, provider-definition or permission changes, hiding, zen mode, and
shutdown cancel work; visual-only pill color and active-theme changes preserve
cached output and refresh scheduling. Stale completions are rejected. Dropping
the refresh worker also cancels its queued and running pane work. Visibility and
focus eligibility are unioned over
attached primary views (and observers' source views), honoring each view's zoom:
a provider runs when at least one presented view satisfies its conditions.

Use `pane-settings --providers [-t pane]` to inspect retained blocked providers,
including while zen mode is active. The display contains only configured names
and finite sanitized reason codes and does not schedule work. An attached primary
may use `pane-settings --retry-provider NAME [-t pane]` after addressing the
reported condition. Retry only clears the exact current block and marks it due;
normal permission, trust, context, and sandbox admission still apply.

Use `show-pane-status [-t pane]` to inspect the active or requested live pane's
resolved status composition. The bounded display reports effective preset and
override provenance, stable occurrence and action ownership, unavailable and
condition-hidden entries, authoritative full/compact/hidden/overflow fitting,
cell budgets, and retained provider pending/blocked/error/stale/refresh-age
metadata. It remains available in zen mode and only reads existing runtime and
cache state: it does not reconcile, schedule, admit, refresh, or execute a
provider. Provider commands, output, environment, source paths, working
directories, and raw admission errors are omitted.

Execution requires trusted source-layer provenance, a structured permission
decision of `Allow`, concrete live pane CWD and filesystem authority, and a
compiled Bubblewrap or Seatbelt launch. `Prompt`, `Forbid`, policy-only or host
access, unavailable sandboxing, and missing context remain blocked without
periodic approval prompts or repeated admission attempts. A changed definition,
configuration generation, or pane context permits a fresh admission attempt.
The outer launcher inherits neither daemon nor pane
credentials. The sandbox payload receives a minimal environment with the
documented `MEZ_PANE_ID` binding. Output is trimmed to one bounded line and is
always inert display text.

### Frame template fields

Window templates support `session.id`, `window.list`, `window.id`,
`window.index`, `window.title`, `window.active`, `window.pane_count`,
`window.buttons`, `window.actions`, `system.uptime`, `datetime.local`,
`layout.name`, `agent.active_count`, `message.unread_count`, and configured
command-backed status pill fields named `pill.<name>`. They may also use
active-pane fields such as `pane.index`, `pane.id`, and `pane.title`.

Pane templates support `session.id`, `window.id`, `window.index`, `pane.id`,
`pane.index`, `pane.title`, `pane.active`, `pane.size`, `pane.primary_pid`,
`pane.process_name`, `pane.exit_status`, `pane.pwd`, `pane.mode`, `pane.status`, `agent.id`,
`agent.name`, `agent.status`, `agent.model`, `agent.reasoning`,
`agent.thinking`, `agent.planning`, `agent.routing`, `agent.latency`, `agent.preset`,
`agent.context_usage`, `policy.mode`, and `history.position`.

### `theme`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `theme.active` | string | `"acid_lime"` | Active built-in or configured theme. |
| `theme.aliases.<alias>` | map value | see below | Alias to `#rgb` or `#rrggbb`. |
| `theme.colors.<slot>` | map value | see below | UI color slot set to a hex color or alias. |

`set-theme` validates and stages complete aliases/color slots before persistence.
A precommit write failure leaves live layers unchanged. If publication is already
confirmed, later apply/event failure remains an error but reports actual persisted
and effective state; live reconciliation does not replay the write. Unknown write
outcomes are not reported as unchanged. The agent `theme.active` action uses the
same boundary and retains partial-effect evidence on failure.

The attached `list-themes` picker uses shared paging/search/copy/save. Navigation
does not preview or mutate; Enter or identifier activation explicitly applies and
refreshes the list without losing search. Its active marker reflects actual
runtime state, independently of the highlighted row. Save exports the retained
raw view, not only search-filtered rows.

Default aliases:

| Alias | Default declaration | Description |
| --- | --- | --- |
| `primary` | `"#bfff00"` | Primary accent. |
| `secondary` | `"#7fbf3f"` | Secondary accent. |
| `tertiary` | `"#d7ff5f"` | Tertiary accent. |
| `thinking` | `"#b8bea8"` | Muted agent thinking/status accent. |
| `danger` | `"#ff5c57"` | Destructive/error accent. |
| `foreground` | `"#eef7d0"` | General foreground. |
| `muted` | `"#7b8b48"` | Muted surface accent. |
| `surface` | `"#1b1f0a"` | General background surface. |
| `container` | `"#2f302b"` | Quiet surface-relative container fill. |
| `container_foreground` | `"#eef7d0"` | General foreground on the container fill. |
| `container_muted_foreground` | `"#8e9e5b"` | Low-emphasis foreground on the container fill. |
| `container_primary_foreground` | `"#bfff00"` | Restrained primary accent on the container fill. |
| `container_secondary_foreground` | `"#7fbf3f"` | Restrained secondary accent on the container fill. |
| `container_tertiary_foreground` | `"#d7ff5f"` | Restrained tertiary accent on the container fill. |
| `container_danger_foreground` | `"#ff5c57"` | Restrained danger accent on the container fill. |
| `danger_foreground` | `"#ff5c57"` | Foreground danger accent. |
| `danger_text` | `"#000000"` | Text placed on the danger accent. |
| `muted_text` | `"#000000"` | Text placed on the muted accent. |
| `primary_foreground` | `"#bfff00"` | Foreground primary accent. |
| `primary_text` | `"#000000"` | Text placed on the primary accent. |
| `secondary_foreground` | `"#7fbf3f"` | Foreground secondary accent. |
| `secondary_text` | `"#000000"` | Text placed on the secondary accent. |
| `tertiary_foreground` | `"#d7ff5f"` | Foreground tertiary accent. |
| `tertiary_text` | `"#000000"` | Text placed on the tertiary accent. |

Default color slots:

| Slot | Default declaration | Description |
| --- | --- | --- |
| `window_frame_fg` | `"primary_foreground"` | Window frame foreground. |
| `window_frame_bg` | `"surface"` | Window frame background. |
| `window_active_fg` | `"primary_text"` | Active window pill foreground. |
| `window_active_bg` | `"primary"` | Active window pill background. |
| `window_inactive_fg` | `"container_muted_foreground"` | Inactive window pill foreground. |
| `window_inactive_bg` | `"container"` | Inactive window pill background. |
| `pane_frame_active_fg` | `"primary_text"` | Active pane frame foreground. |
| `pane_frame_active_bg` | `"primary"` | Active pane frame background. |
| `pane_frame_inactive_fg` | `"container_muted_foreground"` | Inactive pane frame foreground. |
| `pane_frame_inactive_bg` | `"container"` | Inactive standalone pane-name background; embedded inactive pane names inherit the adjoining pane status-bar fill. |
| `pane_border_active_fg` | `"primary_foreground"` | Active pane border foreground. |
| `pane_border_active_bg` | `"surface"` | Active pane border background. |
| `pane_border_inactive_fg` | `"muted"` | Inactive pane border foreground. |
| `pane_border_inactive_bg` | `"surface"` | Inactive pane border background. |
| `pane_divider_fg` | `"muted"` | Pane divider foreground. |
| `pane_divider_bg` | `"surface"` | Pane divider background. |
| `frame_fill_fg` | `"foreground"` | Frame fill foreground. |
| `frame_fill_bg` | `"surface"` | Frame fill background. |
| `scroll_indicator_fg` | `"primary_text"` | Scroll indicator foreground. |
| `scroll_indicator_bg` | `"primary"` | Scroll indicator background. |
| `pane_progress_fg` | `"primary_text"` | Pane progress foreground. |
| `pane_progress_bg` | `"primary"` | Pane progress background. |
| `pane_pwd_fg` | `"container_muted_foreground"` | Pane working-directory pill foreground. |
| `pane_pwd_bg` | `"container"` | Pane working-directory pill background. |
| `window_status_uptime_fg` | `"container_secondary_foreground"` | Uptime and custom status foreground with a restrained secondary accent. |
| `window_status_uptime_bg` | `"container"` | Uptime status background. |
| `window_status_datetime_fg` | `"container_tertiary_foreground"` | Date/time status foreground with a restrained tertiary accent. |
| `window_status_datetime_bg` | `"container"` | Date/time status background. |
| `iroh_status_good_fg` | `"primary_text"` | Healthy Iroh-status pill foreground. |
| `iroh_status_good_bg` | `"primary"` | Healthy Iroh-status pill background. |
| `iroh_status_degraded_fg` | `"tertiary_text"` | Degraded Iroh-status pill foreground. |
| `iroh_status_degraded_bg` | `"tertiary"` | Degraded Iroh-status pill background. |
| `iroh_status_poor_fg` | `"danger_text"` | Poor Iroh-status pill foreground. |
| `iroh_status_poor_bg` | `"danger"` | Poor Iroh-status pill background. |
| `iroh_status_unknown_fg` | `"container_muted_foreground"` | Unknown or stale Iroh-status pill foreground. |
| `iroh_status_unknown_bg` | `"container"` | Unknown or stale Iroh-status pill background. |
| `prompt_fg` | `"primary_foreground"` | Command prompt foreground. |
| `prompt_bg` | `"surface"` | Command prompt background. |
| `agent_prompt_fg` | `"#ffffff"` | Agent prompt foreground. |
| `agent_prompt_bg` | `"#20250c"` | Agent prompt background. |
| `agent_transcript_user_fg` | `"primary_foreground"` | Agent transcript user foreground. |
| `agent_transcript_user_bg` | `"surface"` | Agent transcript user background. |
| `agent_transcript_assistant_fg` | `"secondary_foreground"` | Agent transcript assistant foreground. |
| `agent_transcript_assistant_bg` | `"surface"` | Agent transcript assistant background. |
| `agent_transcript_status_fg` | `"thinking"` | Agent status/thinking foreground. |
| `agent_transcript_status_bg` | `"surface"` | Agent status/thinking background. |
| `agent_transcript_error_fg` | `"danger_foreground"` | Agent error foreground. |
| `agent_transcript_error_bg` | `"surface"` | Agent error background. |
| `agent_transcript_command_fg` | `"tertiary_foreground"` | Agent command foreground. |
| `agent_transcript_command_bg` | `"surface"` | Agent command background. |
| `agent_transcript_peer_sender_fg` | `"tertiary_foreground"` | Name marker of a peer message received into this pane. |
| `agent_transcript_peer_sender_bg` | `"surface"` | Received peer name marker background. |
| `agent_transcript_peer_recipient_fg` | `"thinking"` | Recipient marker of an accepted outbound peer message from this pane. |
| `agent_transcript_peer_recipient_bg` | `"surface"` | Accepted outbound recipient marker background. |
| `agent_transcript_parent_fg` | `"foreground"` | Neutral foreground name marker for parent-supplied delegated-work provenance. |
| `agent_transcript_parent_bg` | `"surface"` | Parent prompt name marker background. |
| `agent_model_fg` | `"container_secondary_foreground"` | Model, preset, and agent-name pill foreground with a restrained secondary accent. |
| `agent_model_bg` | `"container"` | Agent model pill background. |
| `agent_reasoning_fg` | `"container_tertiary_foreground"` | Agent reasoning pill foreground with a restrained tertiary accent. |
| `agent_reasoning_bg` | `"container"` | Agent reasoning pill background. |
| `agent_status_idle_fg` | `"container_muted_foreground"` | Idle agent status foreground. |
| `agent_status_idle_bg` | `"container"` | Idle agent status background. |
| `agent_status_running_fg` | `"container_primary_foreground"` | Running agent status foreground with a restrained primary accent. |
| `agent_status_running_bg` | `"container"` | Running agent status background. |
| `agent_status_blocked_fg` | `"container_tertiary_foreground"` | Blocked agent status foreground with a restrained tertiary accent. |
| `agent_status_blocked_bg` | `"container"` | Blocked agent status background. |
| `agent_approval_attention_fg` | `"danger_text"` | Approval-attention foreground for pane, window, and group pills. |
| `agent_approval_attention_bg` | `"danger"` | Approval-attention background for pane, window, and group pills. |
| `agent_status_failed_fg` | `"container_danger_foreground"` | Failed agent status foreground with a restrained danger accent. |
| `agent_status_failed_bg` | `"container"` | Failed agent status background. |
| `display_overlay_fg` | `"container_foreground"` | Display overlay foreground. |
| `display_overlay_bg` | `"container"` | Display overlay background. |
| `copy_selection_fg` | `"primary_text"` | Copy selection foreground. |
| `copy_selection_bg` | `"primary"` | Copy selection background. |
| `syntax_plain_fg` | `"foreground"` | Plain syntax foreground. |
| `syntax_plain_bg` | `"surface"` | Plain syntax background. |
| `syntax_keyword_fg` | `"primary_foreground"` | Keyword syntax foreground. |
| `syntax_keyword_bg` | `"surface"` | Keyword syntax background. |
| `syntax_string_fg` | `"tertiary_foreground"` | String syntax foreground. |
| `syntax_string_bg` | `"surface"` | String syntax background. |
| `syntax_comment_fg` | `"thinking"` | Comment syntax foreground. |
| `syntax_comment_bg` | `"surface"` | Comment syntax background. |
| `syntax_type_fg` | `"secondary_foreground"` | Type syntax foreground. |
| `syntax_type_bg` | `"surface"` | Type syntax background. |
| `syntax_function_fg` | `"primary_foreground"` | Function syntax foreground. |
| `syntax_function_bg` | `"surface"` | Function syntax background. |
| `syntax_number_fg` | `"tertiary_foreground"` | Number syntax foreground. |
| `syntax_number_bg` | `"surface"` | Number syntax background. |
| `syntax_operator_fg` | `"muted"` | Operator syntax foreground. |
| `syntax_operator_bg` | `"surface"` | Operator syntax background. |

### `themes.<name>`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `themes.<name>.aliases.<alias>` | string | omitted | Custom named theme alias. |
| `themes.<name>.colors.<slot>` | string | omitted | Custom named theme color slot. |

Custom named themes may omit aliases and slots. Omitted values inherit from the
built-in `deepforest` base.

Built-in theme names include `deepforest`, `apprentice`, `gruvbox_dark`,
`gruvbox_light`, `solarized_dark`, `solarized_light`, `monokai`, `dracula`, `nord`,
`tokyo_night`, `catppuccin_latte`, `catppuccin_frappe`,
`catppuccin_macchiato`, `catppuccin_mocha`, `one_half_dark`,
`one_half_light`, `onedark`, `rose_pine`, `rose_pine_moon`, `rose_pine_dawn`,
`kanagawa`, `everforest_dark`, `everforest_light`, `ayu`, `ayu_dark`,
`ayu_light`, `ayu_mirage`, `acid_lemon`, `acid_tangerine`, `acid_lime`,
`acid_grapefruit`, `high_contrast_dark`, and `high_contrast_light`.

Built-ins derive quiet, low-chroma container fills from their base surface for
persistent chrome and metadata. Saturated palette accents are reserved for
active selection and meaningful success, warning, blocked, or failure states.
Text-bearing pairs are contrast-managed while each named family retains its
defining palette anchors.

Built-ins fall into three fidelity groups. `apprentice`, `nord`, `tokyo_night`,
`catppuccin_latte`, `catppuccin_frappe`, `catppuccin_macchiato`,
`catppuccin_mocha`, `rose_pine`, `rose_pine_moon`, `rose_pine_dawn`,
`kanagawa`, `everforest_dark`, `everforest_light`, `dracula`, `monokai`,
`one_half_dark`, `one_half_light`, `onedark`, `ayu`, `ayu_dark`, `ayu_light`,
and `ayu_mirage` are upstream-family adaptations whose core base, foreground,
accent, muted, and danger anchors are expected to remain recognizable against
the named family. `gruvbox_dark`, `gruvbox_light`, `solarized_dark`, and
`solarized_light` are interpretive family adaptations that intentionally choose
Mezzanine UI anchors from canonical families rather than strict editor-theme
semantic slots. `deepforest`, the four `acid_*` themes, `high_contrast_dark`,
and `high_contrast_light` are Mezzanine-native themes.

### `history`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `history.lines` | integer | `10000` | Maximum retained history lines per pane. |
| `history.rotate_lines` | integer | `1000` | Number of old lines to evict on overflow. |
| `history.saved_sessions_limit` | integer | `10000` | Maximum active saved agent conversations retained after age expiry. Named active sessions count toward the cap; archives do not. |
| `history.saved_sessions_retention_days` | integer | `90` | Maximum age in days since an active conversation's latest durable activity. Expiry runs before count enforcement. |
| `history.persist` | boolean | `true` | Persist retained history across supported restarts. |

### `memory`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `memory.enabled` | boolean | `true` | Enable persistent memory commands, durable memory loading, and gated on-demand memory MAAP actions. |
| `memory.max_records` | integer | `5000` | Retention cap for persistent records before archival or pruning. |
| `memory.max_bytes` | integer | `10485760` | Persistent memory content-byte cap enforced by `mez memory prune`. |
| `memory.fts_enabled` | boolean | `true` | Enable SQLite FTS candidate search for memory queries. |
| `memory.archive_before_prune` | boolean | `true` | Archive non-expired over-limit records before destructive pruning. |
| `memory.default_ttl_days` | integer | `180` | Default retention horizon for model-generated memory records when the model does not provide `expires_in_days`. Records store this as an expiration duration so selected-and-used memories refresh their expiry from wall-clock time. |

### `issues`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `issues.enabled` | boolean | `true` | Enable local SQLite project issue tracking through `mez issue`, `/issue`, and gated issue MAAP actions. |
| `issues.database_path` | string | `""` | Optional database path override; empty uses `<config_root>/issues.sqlite`. Relative paths are created privately under `<config_root>`; absolute paths are opened as caller-owned locations without creating or chmodding the parent directory. |

Issue records include a required single-line title, an `open`, `in-progress`,
or `resolved` state, optional body text for the stable issue description, and
optional mutable notes for working progress, handoff context, and next steps.
New records default to `open`, normal issue queries return open records unless a
state filter is supplied, and resolved records remain stored for history. The
intended lifecycle is `open` -> `in-progress` -> `resolved`; reopening sets the
state to `open`. The `mez issue`, `/issue`, and gated MAAP issue surfaces can
set an initial state and update state and notes without rewriting the issue
description.

### `agents`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `agents.default_provider` | string | `"openai"` | Provider profile used by default. |
| `agents.default_model_profile` | string | `"default"` | Model profile used by default. |
| `agents.active_turn_sleep_inhibition` | string | `"disabled"` | Primary-user-only host power policy: `disabled`, `system` (best-effort prevention of automatic idle system sleep), or `system-and-display` (also request display wakefulness where supported; higher battery use). It is held only while at least one canonical agent turn is `Running`, including a detached session, and releases when the final turn settles or the runtime stops or fails. Native Linux uses systemd-logind's `idle` inhibitor and the desktop `org.freedesktop.ScreenSaver` service; WSL is unsupported. macOS uses IOKit assertions. Unsupported platforms and failed requests are nonfatal, and unavailable display inhibition may leave system-only protection. Neither mode overrides explicit sleep, lid-close, thermal, or critical-battery safeguards, and model-authored config changes cannot alter it. See [Power inhibition](../operations/power-inhibition.md). |
| `agents.shell_only` | boolean | `true` | Accepted declaration, not a runtime execution switch. Changing it does not enable another local executor or prohibit explicit process integrations such as MCP and hooks. Use `agents.shell_mode` for shell transport and `agents.enabled_actions` for the action catalog. |
| `agents.enabled_actions` | string array | ordinary executable MAAP actions | Authoritative action allowlist captured as a full schema-bearing snapshot when an agent session or child session is created. Ordinary provider requests, retries, repairs, continuations, and failure summaries retain that exact snapshot, including `spawn_agent` sizing metadata and the complete resolved execution profile for each size, even if configuration reloads while the session remains open. New sessions use the current configuration. Legacy snapshots without a resolved sizing profile remain readable but reject explicit sizing selections. Internal non-MAAP interaction kinds suppress tool emission without changing the stored catalog. Valid values are `say`, `shell_command`, `apply_patch`, `web_search`, `fetch_url`, `send_message`, `wait`, `spawn_agent`, `close_agent`, `config_change`, `mcp_server_search`, `mcp_server_get`, `mcp_call`, `memory_search`, `memory_store`, `list_agents`, `issue_add`, `issue_update`, `issue_query`, and `issue_delete`, plus optional paired `request_skills` and `call_skill`. Defaults omit the skill pair; eligible live discovery policy is additionally required at capture and loading. Controller-only capability negotiation is not configurable. Integration availability, permission, subagent depth and terminal-profile policy, and argument checks still run when an enabled action is selected and return explicit action results when it cannot run. |
| `agents.shell_mode` | string | `"native"` | Default agent shell execution transport: `native` runs each action in a freshly spawned shell inferred from the pane root process without sending pane input; `pane` sends shell-backed actions through the pane shell. Use `/shell-mode status` to view the effective pane mode, configured global mode, and override provenance in the pager. Use `/shell-mode pane` or `/shell-mode native` for an active-pane override, or append `--global` to persist the default for panes without an override. |
| `agents.compaction_mode` | string | `"summary"` | `summary` generates a lossy head; `raw_tail` omits optional old context with no compactor calls or auxiliary usage. `/compaction-mode summary\|raw_tail` sets a live-pane override; `reset` removes it. Append `--global` to persist/reset the primary-file default while preserving layer precedence and pane overrides. Status reports selection and actual pending/durable/failed write state. Captured per admission; changing it does not rewrite saved history. |
| `agents.compaction_raw_retention_percent` | integer | `10` | Optional newest complete raw suffix for all three triggers; 1 to 100. Raw mode reserves fixed/protected input first, never backfills past a newer oversized group, and can prune further whole optional groups only after actual provider input rejection. |
| `agents.routing` | boolean | `false` | Enable pane-local routing selection by default. |
| `agents.action_failure_retry_limit` | integer | `5` | Self-correction attempts per repeated correctable action failure signature other than `apply_patch`. |
| `agents.maap_repair_attempt_limit` | integer | `5` | Corrective requests per MAAP negotiation phase before an action batch is accepted. Accepts `0` (disable) through `15`; the separate 16-provider-call ceiling still applies. |
| `agents.provider_error_retry_limit` | integer | `5` | Retries after eligible transient provider failures; accepts `0` to disable finite retries and values through `4294967295`. Delays begin at one second and use exponential backoff capped at 15 minutes. |
| `agents.provider_error_retry_unlimited` | boolean | `false` | Continue eligible transport failures, rate limits, retry hints, 5xx responses, and transient provider outages beyond the finite retry count. Context/output-limit recovery and non-retryable failures remain bounded. Stop, cancellation, and runtime shutdown still terminate retry work. |
| `agents.turn_timeout_ms` | integer | `1800000` | Total wall-clock deadline, in milliseconds, snapshotted for each new agent turn; must be positive. |
| `agents.native_shell_timeout_ms` | integer | `600000` | Default maximum, in milliseconds, for native-mode `shell_command` actions; 1 to 86400000. Each turn snapshots the value at creation. The effective native timeout is the earliest of this value, any explicit per-action timeout, and the remaining turn budget. Pane-shell actions do not use this setting. |
| `agents.loop_limit` | integer | `8` | Maximum iterations for a `/loop`; must be positive. |
| `agents.peer_message_loop_limit` | integer | `1000` | Maximum peer-message-triggered turns started for one agent before further inbox mail stays pending; must be positive. Direct user input resets the count. |
| `agents.peer_message_log_mode` | string | `"normal"` | Pane echo verbosity for peer MMP traffic. In `normal` (default), canonical `text/plain; charset=utf-8` renders literally and supported `text/markdown` uses the safe Markdown renderer; JSON, binary, missing-media-type, and other payloads create no pane rows or presentation records. An accepted eligible model-authored send may create one `${recipient}<` row at its sender, while receivers create `{sender}>` rows only on commit; verbose mode logs bounded raw payloads for other accepted media, but runtime bridge traffic remains receiver-only. Sender rows prove acceptance or queueing only and never affect provider context, user trust, approvals, routing, turns, receipts, or cursors. Suppression is presentation-only, and settlement-time eligibility persists across replay. |
| `agents.session_title_policy` | string | `"generated"` | Source of the saved-session title shown in `/resume` rows and prompt completions. `generated` (default) sends one bounded side-channel request after the first prompt and then a bounded refresh every five inbound prompts (user or parent/peer), and uses the stored generated title, else the bounded objective, else the first prompt. Those requests always use the fast provider tier when supported, remain optional display work, and never block or fail a turn; `objective`, `last_prompt`, and `first_prompt` mirror that single source and never use the stored generated title. A manual `/name-session` name always wins, and `/name-session --clear` restores the derived title. Switching the policy away from `generated` is the opt-out and performs no provider call. |
| `agents.session_title_model_profile` | string | `""` | Optional model profile used only for that bounded generated session title; empty uses the conversation's own model profile, and a configured name that no longer resolves also falls back to it. A name that is not configured in `model_profiles` is rejected by validation. |
| `agents.custom_system_prompt` | string | `""` | User-owned system prompt appended after built-in prompt content. |
| `agents.default_personality` | string | `""` | Default personality profile id; empty means none. |
| `agents.always_exposed_mcp_servers` | string array | `[]` | MCP server ids whose compact safe directory metadata is exposed through append-only catalog snapshots on every applicable model turn. The directory makes a server referencable; `mcp_server_get` must retrieve its complete tool contract before `mcp_call`. Unchanged catalogs are reused; configuration, discovery, schema, or availability changes append an authoritative transition. Availability alone does not instruct the model to use a server, and the live registry still controls callability. |
| `agents.auto_sizing` | table | see below | Model auto-sizing settings. |
| `agents.subagent_placement` | string | `"new-window"` | Legacy compatibility hint; children use dedicated subagent windows in the parent's window group, not ordinary windows. Current nested descendants can share an existing subagent window with their parent when capacity permits; this is a gap from SPEC's stricter separate-window requirement. |
| `agents.max_concurrent_agents` | integer | `4` | Global active-agent limit; parents waiting for routed, joined, or macro dependencies release capacity and reacquire it fairly before continuing. |
| `agents.max_queued_turns` | integer | `256` | Maximum scheduler-queued agent turns; must be positive. |
| `agents.max_queued_bytes` | integer | `4194304` | Maximum estimated bytes retained across scheduler-queued turns; must be positive. |
| `agents.max_root_subagents` | integer | `4` | Maximum subagents a root agent may spawn. |
| `agents.max_subagents_per_subagent` | integer | `2` | Maximum child subagents for each subagent. |
| `agents.max_subagent_panes_per_window` | integer | `4` | Maximum subagent panes per window. |
| `agents.subagent_wait_policy` | string | `"join"` | Default wait behavior for spawned subagents. |
| `agents.name_mode` | string | `"machine"` | Prospective display-name allocation mode for primary and child agents: `machine`, `alien`, `human`, or `literal`. Reloading or a live config change affects only new identities and never renames existing lineage or persisted conversations. Schema 101 maps exact legacy `nonhuman` to `machine`; project overlays require an authored update. Canonical agent IDs and authority remain unchanged. |
| `agents.max_depth` | integer | `2` | Maximum subagent tree depth. |

The same resolved conversation title labels unfocused/read-only composer headers
at comfortable geometry. Manual names retain precedence; unavailable titles fall
back to `agent draft`. The label is distinct from `agents.name_mode` identities
and pane/window titles, and is cell-truncated without changing draft bytes or
requesting another generated title during rendering or focus changes.

### `agents.auto_sizing`

Before provider authentication, every model-profile selector defaults to
`"default"`, which the runtime can resolve without a materialized provider
catalog. In a TOML primary configuration, the first successful built-in
provider login replaces these selectors with that provider's catalog choices.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `agents.auto_sizing.root_routing_policy` | string | `"subagent"` | Where automatic sizing runs a root turn: `subagent` or `in-place`. |
| `agents.auto_sizing.router_model_profile` | string | `"default"` before login | Profile used to classify turn size. |
| `agents.auto_sizing.small_model_profile` | string | `"default"` before login | Profile for small turns. |
| `agents.auto_sizing.medium_model_profile` | string | `"default"` before login | Profile for medium turns. |
| `agents.auto_sizing.large_model_profile` | string | `"default"` before login | Profile for large turns. |
| `agents.auto_sizing.allowed_reasoning_efforts` | string array | `["low", "medium", "high", "xhigh"]` | Reasoning efforts the router may select. |
| `agents.auto_sizing.fallback_policy` | string | `"use-default-profile"` | Fallback for invalid router decisions; routing-model provider request failures are surfaced as turn errors. |

### `providers.<name>`

The first-launch configuration contains no provider entries. The declarations
below are built-in catalog values added to a TOML primary configuration after a
provider's authentication succeeds; later provider logins add their catalog
without replacing an existing default selection. Authentication does not
rewrite YAML or JSON primary configurations.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `providers.<name>.kind` | string | `providers.openai.kind = "openai"` | Provider brand/default profile kind. Built-ins include `openai`, `anthropic`, `deepseek`, and legacy `openai-compatible`. |
| `providers.<name>.api` | string | `providers.openai.api = "openai-responses"` | Wire API compatibility: `openai-responses`, `openai-chat-completions`, `anthropic-messages`, or `deepseek-chat-completions`. |
| `providers.<name>.auth_profile` | string | `providers.openai.auth_profile = "default"` | Auth profile id. |
| `providers.<name>.base_url` | string | `providers.openai.base_url = ""` | Optional API base URL. Empty uses provider default. |
| `providers.<name>.models` | table | see below | Reusable provider-scoped model records. Empty may use provider built-ins. |
| `providers.<name>.default_model` | string | `providers.openai.default_model = "gpt-6-sol"` | Default model for the provider. |
| `providers.<name>.unknown_model_policy` | string | `"conservative"` | Policy for models without resolvable metadata: `conservative` (default) keeps only the required compatibility floor, `api-default` applies the provider's API-wide defaults. |
| `providers.<name>.options` | table | `{}` | Provider-specific non-secret options. |
| `providers.anthropic.options.anthropic_version` | string | omitted | Optional Anthropic Messages API version header; defaults to `2023-06-01`. |
| `providers.anthropic.options.default_max_tokens` | integer | omitted | Fallback Anthropic `max_tokens` budget when the selected model profile omits `max_output_tokens`; `max_tokens` is accepted as an alias. |
| `providers.openai.options.organization_id` | string | omitted | Optional OpenAI organization header for API-key requests. |
| `providers.openai.options.project_id` | string | omitted | Optional OpenAI project header for API-key requests. |
| `providers.<name>.access_support` | table of strings | omitted | OpenAI Responses only. Non-secret program selections sent as `access_programs` in the JSON body. |

To select programs for an existing OpenAI Responses provider, add a table
to `config.toml`, replacing `openai` with the provider's configured name:

```toml
[providers.openai.access_support]
cyber = "daybreak_blue"
```

Use one entry per program. Names and values must be non-empty printable
strings. Mez sends them on all Responses requests for that provider, including
streaming requests and requests to a custom base URL. An empty or omitted table
sends no `access_programs` field. This does not grant account access; the
service decides which selections are supported. Do not put credentials here.

Each `providers.<name>.models.<entry>` record requires `id` and may define
`display_name`, `aliases`, `context_window_tokens`, `max_input_tokens`,
`max_output_tokens`, `reasoning_levels`, `capabilities`, and a non-secret
string-valued `provider_options` table. The entry key is a path-safe local
identity; `id` is the canonical provider-facing model id. Ids and aliases must
be unique within a provider. Token limits must be positive integers, but Mez
does not constrain their relationship; the provider remains authoritative for
whether a user-selected combination is supported.

Manage these records with `mez config model list PROVIDER`, `add PROVIDER ID`,
`update PROVIDER ID`, `remove PROVIDER ID`, and `sync PROVIDER`. The canonical id is opaque;
Mez derives a deterministic path-safe entry key and appends `-2`, `-3`, and so
on when normalized keys collide. `update` changes only supplied fields and has
explicit clear/remove flags. Removing or renaming an id is refused while the
provider's `default_model` or one of that provider's model profiles references
it. The commands accept the same user or trusted-project `--scope` and `--file`
targets as other offline config mutations and validate before persistence.

`mez config model sync PROVIDER` queries the selected provider's raw live
catalog. It previews by default; `--apply` persists, and independent `--prune`
includes configured-only records in the proposed removals. Without `--prune`,
an absent live observation never removes a configured record. A prune
application is atomic and is refused if any proposed record is selected by the
provider default or a provider-matching model profile, including through an
alias. Project targets may inherit connection fields from user configuration,
but sync writes only minimal model records to the selected project layer.

Sync matches exact provider-facing ids and fills only omitted `display_name`,
`reasoning_levels`, `context_window_tokens`, `max_input_tokens`,
`max_output_tokens`, and `capabilities`. Explicit metadata, including empty
lists, remains authoritative; aliases and provider options are never replaced.
The deterministic output reports additions, fill-only updates, conflicts,
retained records, proposed removals, and blockers. Failed or unsupported
catalog requests leave the file unchanged and direct the caller to
`mez config model add PROVIDER MODEL_ID`. Credentials are neither persisted nor
included in output.

Each metadata field resolves independently in this order: explicit
`model_profiles.<name>` override, configured provider-model record, discovered
provider catalog, shipped default-config model records, then the
`unknown_model_policy` fallback. Omitted token limits remain unknown unless a
shipped default-config record documents them; a generic runtime fallback does
not invent limits. Configured `reasoning_levels` and `capabilities` replace
lower lists even when explicitly empty. Provider option maps merge per key in
this order: provider root, discovered model, configured model, profile. The
last value for a key wins.

`reasoning_levels` and `capabilities` are vocabulary-validated at config load
and before persistence. Capability tags use one provider-neutral vocabulary
(`native_thinking`, `function_tools` with `function_calling`/`tool_use`/`tools`
aliases, `forced_tool_choice`, `streaming`, `max_output_tokens` with
`max_output_token_control` alias, OpenAI Responses cache-generation declarations
`openai_prompt_cache_gpt45`, `openai_prompt_cache_earlier`, `openai_prompt_cache_gpt55`, and
`openai_prompt_cache_gpt56`, plus `openai_prompt_cache_explicit` and the
informational `vision` tag). The OpenAI
cache-generation tags are mutually exclusive and allow a configured canonical
model record to establish cache-control behavior when its identifier is custom.
`openai_prompt_cache_explicit` is valid only with GPT-5.6-or-newer generation
metadata and makes Responses emit one semantic `input_text` cache breakpoint.
OpenAI Responses cache keys are derived from provider/session identity plus a
typed, content-free workload purpose. Ordinary requests remain session-scoped;
internal auto-sizing requests use a separate router purpose so missing session
metadata cannot collapse unrelated traffic. Pre-GPT-5.6 router traffic uses a
bounded deterministic shard for routing affinity, while GPT-5.6-or-newer keeps
an agent boundary for cache accounting and anti-probing isolation. Diagnostics
report the purpose and a partition digest, never the raw identity or prompt.
Reasoning-level vocabularies are per provider: DeepSeek accepts `low`, `high`,
and `max` (the `xhigh` alias maps to `max`); OpenAI Responses accepts `low`,
`medium`, `high`, and `xhigh`, with `none` and `max` also accepted for the
configured `gpt-6-astra`, `gpt-6-sol`, and `gpt-6-luna` records. Anthropic
Messages accepts `low`, `medium`, `high`, `xhigh`, and `max`. Unknown adapter
kinds stay permissive. A model
profile whose `reasoning_profile` cannot be matched against resolvable
metadata is rejected at validation time; renaming or deleting a model record
therefore requires re-declaring its `reasoning_levels` and `capabilities`.

The shipped default-config records for `deepseek-flash` (DeepSeek-V4.1-Flash)
and the retained `deepseek-v4-pro` tier declare reasoning levels `low`, `high`,
and `max`. They also declare capability tags `native_thinking`,
`function_tools`, `forced_tool_choice`, `streaming`, and `max_output_tokens`.
Omitting either list allows this lower-precedence metadata to fill the gap; an
explicitly empty list clears it. The built-in DeepSeek records use a `1000000`
token context window with `384000` maximum output tokens and `616000` maximum
input tokens, so reserved output still fits inside the documented window.
These declarations use existing fields and do not change the configuration
schema version.

A profile may use a configured alias; Mez stores and displays the canonical
model `id`. Profiles may also name unlisted custom models. A provider catalog
refresh adds discovered models and fills missing metadata but does not hide
configured models or replace explicit local values. It rematerializes future
profile resolutions; in-flight turns retain their cloned profile. Config reload
rebases retained generated profiles against the new model base. Catalog fetches
use provider-root connection options only, while concrete model requests use
the selected profile's effective merged options.

Example configured base metadata:

```toml
[providers.openai.models.gpt-6-sol]
id = "gpt-6-sol"
display_name = "GPT-6 Sol"
aliases = ["sol"]
context_window_tokens = 1050000
max_input_tokens = 922000
max_output_tokens = 128000
reasoning_levels = ["none", "low", "medium", "high", "xhigh", "max"]
capabilities = ["tool_use", "vision"]

[providers.openai.models.gpt-6-sol.provider_options]
service_tier = "priority"
```

Provider `api` selects the reusable wire adapter independently from provider
brand/defaults. Use `openai-responses` for Responses-compatible backends,
`openai-chat-completions` for generic Chat Completions-compatible backends,
`anthropic-messages` for the Anthropic Messages dialect,
`deepseek-chat-completions` for the DeepSeek Chat Completions dialect. Configure
one provider entry per backend, set `base_url` to the backend API base such as
`https://api.example.com/v1`, and provide `models` plus `default_model` unless
the backend's `/models` endpoint is sufficient for live catalog refresh.

The `openai-responses` adapter defaults to `tool_choice = "named"` for MAAP.
If a compatible server such as LM Studio rejects object-valued tool choice,
set `tool_choice = "required"` in that provider's `options` table (for example,
`[providers.lmstudio.options]`). This changes the `/responses` request to use
a string and still sends the single MAAP function tool. Loading a JSON schema
in the LM Studio UI does not change API tool selection. The `maap_output` and
`structured_output` settings in the LM Studio example below are for
`openai-chat-completions`, not `openai-responses`.

For an OpenAI-branded entry (`kind = "openai"`) using
`api = "openai-chat-completions"`, an empty `base_url` selects OpenAI's direct
`https://api.openai.com/v1` endpoints. It requires an API key rather than a
ChatGPT browser/device credential, sends configured organization/project routing
headers, and defaults output budgets to `max_completion_tokens`. Named generic
compatible entries retain their local or explicitly configured endpoints and
their ordinary optional-auth and `max_tokens` defaults.
The generic `openai-chat-completions` adapter uses the canonical OpenAI-style
function-tool surface and does not send DeepSeek thinking fields,
`reasoning_content`, or DeepSeek MAAP shim function names. Generic compatible
providers can tune MAAP behavior with provider options such as `tool_calls`
(`auto`, `enabled`, or `disabled`), `tool_choice` (`named`, `required`, `auto`,
or `disabled`), `parallel_tool_calls` (`auto`, `enabled`, or `disabled`),
`maap_output` (`auto`, `tools`, or `structured_json`),
`structured_output` (`auto`, `json_object`, `json_schema`, or `disabled`),
`output_token_field` (`max_tokens` or `max_completion_tokens`), and
`maap_surface` (`canonical_batch` or `content_json`). The string option
`streaming` defaults to `disabled`; set it to `enabled` only when the backend
implements standard OpenAI Chat Completions SSE chunks. Enabled streaming does
not auto-detect or fall back to unary JSON: malformed, non-SSE, provider-error,
or unterminated responses fail with a compatibility diagnostic. Supported
enabled aliases are `enable`, `true`, `yes`, and `on`; disabled aliases are
`disable`, `false`, `no`, and `off`. Provider option values are strings, so use
`streaming = "true"`, not a bare TOML boolean. Generic history emits native
`role = "tool"` messages only when a validated non-empty `tool_call_id` matches
the owning assistant call. Successful native calls retain their exact assistant
`tool_calls` objects and replay matching result messages immediately afterward
in declaration order, but only for the same configured provider and
`openai-chat-completions` API. Partial, reordered, duplicate, late, unknown, or
foreign native chains fall back to neutral history. Canonical action evidence without native identity,
including content or structured-JSON MAAP results, is retained once under the
configured `developer` role or `system` compatibility fallback and is marked
as non-user-authored. Mezzanine does not fabricate call IDs, and this safe
fallback requires no backend-specific option. LM Studio-style model
catalog capability tags such as `tool_use` are retained in provider model
metadata and copied into runtime-generated profile options as
`model_capabilities`. By default Mezzanine sends the canonical
`submit_maap_action_batch` tool with string `tool_choice = "required"`; use
`tool_choice = "named"` only for backends that accept object-valued named tool
selection. Set `maap_output = "structured_json"` and
`structured_output = "json_schema"` for LM Studio/local models that obey JSON
Schema response formats more reliably than native OpenAI tool-call emission.
Mezzanine sends the live schema automatically in this mode. To test manually
in LM Studio, paste the [MAAP batch JSON schema](../reference-manual/protocols/maap.schema.json)
into the Structured Output schema field.

The native `anthropic-messages` adapter uses Anthropic `tool_use` as the MAAP
carrier, maps profile `max_output_tokens` to wire `max_tokens`, and accepts
provider options `anthropic_version`, `reasoning_effort`, plus
`default_max_tokens`. It serializes non-empty reasoning effort as Anthropic
`output_config.effort`. It uses Anthropic Console API-key credentials.
Anthropic providers reject OpenAI-compatible or
DeepSeek-only provider options such as `maap_output`, `structured_output`,
`tool_choice`, `parallel_tool_calls`, `output_token_field`, `maap_surface`,
`prompt_cache_retention`, and `thinking`.

Example LM Studio-compatible provider:

```toml
[providers.lmstudio]
kind = "openai-compatible"
api = "openai-chat-completions"
auth_profile = "default"
base_url = "http://localhost:1234/v1"

[providers.lmstudio.models]

[providers.lmstudio.options]
maap_output = "structured_json"
structured_output = "json_schema"
tool_choice = "required" # only used when maap_output selects native tools
parallel_tool_calls = "disabled"
streaming = "enabled" # optional; backend must implement standard OpenAI SSE
```

The empty model table avoids guessing which model LM Studio currently serves
or inventing token limits and capabilities. Use
`mez config model sync lmstudio` to preview the raw catalog and add `--apply`
for durable records, or persist one exact provider-facing model ID with
`mez config model add lmstudio MODEL_ID`. Then create a profile using that exact
ID; a provider connection alone does not make `/model` switch providers:

```sh
MODEL_ID='replace-with-the-exact-id-from-the-catalog'
mez config set model_profiles.lmstudio-default.provider lmstudio
mez config set model_profiles.lmstudio-default.model "$MODEL_ID"
mez config validate
```

Reload configuration or start a new session, then select `/model lmstudio-default`
in the agent shell. `/model list` now inspects the active LM Studio provider.
`/refresh-provider-info` refreshes all configured providers' session catalogs;
it does not switch the active provider or persist model records.
Missing stored credentials are allowed for this generic
compatible connection, so local servers that do not require authentication need
no `mez auth login`. Runtime refresh retains its
configured/built-in fallback behavior; durable sync never plans from that
merged cache and requires explicit `--prune` before treating absence as removal
evidence.

### `model_profiles.<name>`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `model_profiles.<name>.provider` | string | required for custom profiles | Provider profile id. |
| `model_profiles.<name>.model` | string | required for custom profiles | Provider model id. |
| `model_profiles.<name>.reasoning_profile` | string | profile-specific | Selected reasoning level. This is distinct from a provider-model record's supported `reasoning_levels` list. |
| `model_profiles.<name>.reasoning_effort` | string | omitted | Compatibility scalar for reasoning effort. |
| `model_profiles.<name>.latency_preference` | string | profile-specific | Latency/cost routing preference: `slow`, `default`, or `fast`. `slow` and `default` both use the standard tier; `fast` uses the premium priority tier. When omitted the API auto-selects. |
| `model_profiles.<name>.multimodal_required` | boolean | profile-specific | Require multimodal model capability. |
| `model_profiles.<name>.multimodal` | boolean | omitted | Compatibility multimodal capability flag. |
| `model_profiles.<name>.context_window_tokens` | integer | profile-specific | Display and compaction context denominator. |
| `model_profiles.<name>.context_limit_tokens` | integer | omitted | Alternative explicit context limit. |
| `model_profiles.<name>.max_input_tokens` | integer | profile-specific | Optional inclusive threshold for provider-reported ordinary execution input. Mez compacts eligible context at a safe continuation boundary after a response reaches it; it does not preflight-gate the current request or guarantee the next one fits. Auxiliary router, compactor, and memory usage is excluded. |
| `model_profiles.<name>.max_output_tokens` | integer | profile/provider-specific | Optional provider output-token cap. Generated built-in provider-model records carry editable defaults where available; a profile override remains authoritative. |
| `model_profiles.<name>.reasoning_levels` | string array | omitted; inherited from model metadata | Supported reasoning-level metadata override, distinct from the selected `reasoning_profile`. Replaces the lower-precedence list; `[]` clears it. Uses the validated reasoning vocabulary described under providers. |
| `model_profiles.<name>.capabilities` | string array | omitted; inherited from model metadata | Provider-neutral capability metadata override. Replaces the lower-precedence list; `[]` clears it. Uses the validated capability vocabulary described under providers. |
| `model_profiles.<name>.provider_options` | table | see below | Provider-specific non-secret model options. |
| `model_profiles.<name>.safety_tier` | string | `"high"` in generated profiles | Safety posture label. |
| `model_profiles.<name>.privacy_tier` | string | `"standard"` in generated profiles | Privacy posture label. |
| `model_profiles.<name>.residency` | string | `"global"` in generated profiles | Data residency label. |
| `model_profiles.<name>.approval_policy` | string | `"ask"` in generated profiles | Approval policy for this profile: `ask`, `auto-allow`, or `full-access`. |
| `model_profiles.<name>.fallback_profiles` | string array | `[]` in generated profiles | Ordered fallback profile ids. |

Built-in model-profile catalog:

| Profile | Field | Default declaration |
| --- | --- | --- |
| `default` | `provider` | `"openai"` |
| `default` | `model` | `"gpt-6-sol"` |
| `default` | `reasoning_profile` | `"high"` |
| `default` | `latency_preference` | `"default"` |
| `default` | `multimodal_required` | `false` |
| `default` | `safety_tier` | `"high"` |
| `default` | `privacy_tier` | `"standard"` |
| `default` | `residency` | `"global"` |
| `default` | `approval_policy` | `"ask"` |
| `default` | `fallback_profiles` | `[]` |
| `auto-size-router` | `provider` | `"openai"` |
| `auto-size-router` | `model` | `"gpt-6-luna"` |
| `auto-size-router` | `reasoning_profile` | `"low"` |
| `auto-size-router` | `latency_preference` | `"fast"` |
| `auto-size-router` | `multimodal_required` | `false` |
| `auto-size-router` | `safety_tier` | `"high"` |
| `auto-size-router` | `privacy_tier` | `"standard"` |
| `auto-size-router` | `residency` | `"global"` |
| `auto-size-router` | `approval_policy` | `"ask"` |
| `auto-size-router` | `fallback_profiles` | `[]` |
| `auto-size-small` | `provider` | `"openai"` |
| `auto-size-small` | `model` | `"gpt-6-luna"` |
| `auto-size-small` | `reasoning_profile` | `"medium"` |
| `auto-size-small` | `latency_preference` | `"fast"` |
| `auto-size-small` | `multimodal_required` | `false` |
| `auto-size-small` | `safety_tier` | `"high"` |
| `auto-size-small` | `privacy_tier` | `"standard"` |
| `auto-size-small` | `residency` | `"global"` |
| `auto-size-small` | `approval_policy` | `"ask"` |
| `auto-size-small` | `fallback_profiles` | `[]` |
| `auto-size-medium` | `provider` | `"openai"` |
| `auto-size-medium` | `model` | `"gpt-6-sol"` |
| `auto-size-medium` | `reasoning_profile` | `"medium"` |
| `auto-size-medium` | `latency_preference` | `"default"` |
| `auto-size-medium` | `multimodal_required` | `false` |
| `auto-size-medium` | `safety_tier` | `"high"` |
| `auto-size-medium` | `privacy_tier` | `"standard"` |
| `auto-size-medium` | `residency` | `"global"` |
| `auto-size-medium` | `approval_policy` | `"ask"` |
| `auto-size-medium` | `fallback_profiles` | `[]` |
| `auto-size-large` | `provider` | `"openai"` |
| `auto-size-large` | `model` | `"gpt-6-astra"` |
| `auto-size-large` | `reasoning_profile` | `"high"` |
| `auto-size-large` | `latency_preference` | `"default"` |
| `auto-size-large` | `multimodal_required` | `false` |
| `auto-size-large` | `safety_tier` | `"high"` |
| `auto-size-large` | `privacy_tier` | `"standard"` |
| `auto-size-large` | `residency` | `"global"` |
| `auto-size-large` | `approval_policy` | `"ask"` |
| `auto-size-large` | `fallback_profiles` | `[]` |
| `anthropic-default` | `provider` | `"anthropic"` |
| `anthropic-default` | `model` | `"claude-sonnet-5"` |
| `anthropic-default` | `reasoning_profile` | `"high"` |
| `anthropic-default` | `latency_preference` | `"default"` |
| `anthropic-default` | `multimodal_required` | `false` |
| `anthropic-default` | `safety_tier` | `"high"` |
| `anthropic-default` | `privacy_tier` | `"standard"` |
| `anthropic-default` | `residency` | `"global"` |
| `anthropic-default` | `approval_policy` | `"ask"` |
| `anthropic-default` | `fallback_profiles` | `[]` |
| `anthropic-default.provider_options` | `prompt_caching` | `"enabled"` |
| `anthropic-fast` | `provider` | `"anthropic"` |
| `anthropic-fast` | `model` | `"claude-haiku-4-5"` |
| `anthropic-fast` | `latency_preference` | `"fast"` |
| `anthropic-fast` | `multimodal_required` | `false` |
| `anthropic-fast` | `safety_tier` | `"high"` |
| `anthropic-fast` | `privacy_tier` | `"standard"` |
| `anthropic-fast` | `residency` | `"global"` |
| `anthropic-fast` | `approval_policy` | `"ask"` |
| `anthropic-fast` | `fallback_profiles` | `[]` |
| `anthropic-fast.provider_options` | `prompt_caching` | `"enabled"` |
| `deepseek-default` | `provider` | `"deepseek"` |
| `deepseek-default` | `model` | `"deepseek-flash"` |
| `deepseek-default` | `reasoning_profile` | `"high"` |
| `deepseek-default` | `latency_preference` | `"default"` |
| `deepseek-default` | `multimodal_required` | `false` |
| `deepseek-default` | `safety_tier` | `"high"` |
| `deepseek-default` | `privacy_tier` | `"standard"` |
| `deepseek-default` | `residency` | `"global"` |
| `deepseek-default` | `approval_policy` | `"ask"` |
| `deepseek-default` | `fallback_profiles` | `[]` |
| `deepseek-default.provider_options` | `thinking` | `"enabled"` |
| `deepseek-fast` | `provider` | `"deepseek"` |
| `deepseek-fast` | `model` | `"deepseek-flash"` |
| `deepseek-fast` | `reasoning_profile` | `"high"` |
| `deepseek-fast` | `latency_preference` | `"fast"` |
| `deepseek-fast` | `multimodal_required` | `false` |
| `deepseek-fast` | `safety_tier` | `"high"` |
| `deepseek-fast` | `privacy_tier` | `"standard"` |
| `deepseek-fast` | `residency` | `"global"` |
| `deepseek-fast` | `approval_policy` | `"ask"` |
| `deepseek-fast` | `fallback_profiles` | `[]` |
| `deepseek-fast.provider_options` | `thinking` | `"enabled"` |

Provider options under a model profile:

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `model_profiles.<name>.provider_options.reasoning_effort` | string | profile-specific | Reasoning effort sent to the provider. |
| `model_profiles.<name>.provider_options.thinking` | string | `"enabled"` for generated DeepSeek profiles | DeepSeek thinking mode override: `enabled` or `disabled`. |

### `model_presets.<name>`

Model presets select a default profile and the profiles automatic sizing uses
for a named provider-oriented choice. Each referenced profile must exist in
`model_profiles`; omitted automatic-sizing profile fields fall back to the
preset's `default_model_profile`.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `model_presets.<name>.default_model_profile` | string | required | Default model-profile id for the preset. |
| `model_presets.<name>.auto_sizing_router_model_profile` | string | `default_model_profile` when omitted | Model-profile id used to classify automatic-sizing requests. |
| `model_presets.<name>.auto_sizing_small_model_profile` | string | `default_model_profile` when omitted | Model-profile id used for small automatically sized turns. |
| `model_presets.<name>.auto_sizing_medium_model_profile` | string | `default_model_profile` when omitted | Model-profile id used for medium automatically sized turns. |
| `model_presets.<name>.auto_sizing_large_model_profile` | string | `default_model_profile` when omitted | Model-profile id used for large automatically sized turns. |
| `model_presets.<name>.allowed_reasoning_efforts` | string array | `[]` when omitted | Allowed automatic-sizing reasoning efforts: `low`, `medium`, `high`, or `xhigh`. |

The built-in catalog defines `openai`, `deepseek`, and `anthropic` presets.
For a TOML primary configuration, each provider's preset and referenced profiles
are materialized after successful authentication for that provider. Select a
preset through the supported model-selection controls; edit the referenced
profiles when changing provider, model, or provider options.

### `permissions`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `permissions.approval_policy` | string | `"full-access"` when the platform's fixed Bubblewrap or Seatbelt executable is present; `"auto-allow"` on Linux or macOS when it is absent; `"ask"` otherwise | Default approval policy: `ask`, `auto-allow`, `full-access`, or primary-user-only `host-access`. Generated configuration selects this together with the platform sandbox backend. `full-access` remains sandboxed; `host-access` executes local shell actions on the host outside the configured sandbox. |
| `permissions.preset` | string | omitted | Optional preset, such as `read-only` or `auto`. |
| `permissions.sandbox` | string | `"bubblewrap"` on Linux with executable `/usr/bin/bwrap`; `"seatbelt"` on macOS with executable `/usr/bin/sandbox-exec`; `"policy-only"` otherwise | Additive confinement backend. Executable presence selects generated and omitted defaults but is not runtime capability proof. Existing configurations are preserved by migration. `policy-only` does not provide OS-level isolation. |
| `permissions.env_whitelist` | string array | `["PATH", "HOME", "SHELL", "TMPDIR", "XDG_CACHE_HOME"]` when omitted | Portable names selected from Mez's immutable server-startup environment snapshot, not the pane shell, and forwarded to native shell commands and their Bubblewrap or Seatbelt payloads. Pane process evidence separately determines shell identity and path authority. Values are bounded and redacted from status and logs; unlisted or unsafe server values are omitted. An explicit `[]` forwards none. Native semantic `apply_patch` runs in process and forwards no shell environment; pane patch helpers retain their fixed environment. |
| `permissions.read_scopes` | string array | omitted | Maximum pane-resolved read authority for the primary agent. When both scope arrays are empty (including omitted arrays), the deepest governing project-trust decision supplies read-write authority only if trusted. Deeper rejected, revoked, or pending decisions withhold fallback; see [project trust](../safety-and-trust/project-trust-and-instructions.md#distinguish-trust-from-filesystem-authority). Empty arrays alone do not disable fallback. Paths unavailable on the active pane are omitted with a warning. On macOS, Seatbelt separately allows read-only access to existing real `/Library/Developer/CommandLineTools` and `/opt/homebrew` directories for toolchain loading; these are not configured scopes or writable grants. |
| `permissions.write_scopes` | string array | omitted | Maximum pane-resolved write authority; write also implies read. When both scope arrays are empty (including omitted arrays), fallback requires the deepest governing project-trust decision to be trusted; a matching trusted ancestor cannot override a deeper negative decision. For read-only project authority, set a non-empty read scope and an empty write scope. Paths unavailable on the active pane are omitted with a warning. |
| `permissions.bubblewrap.executable` | string | `"/usr/bin/bwrap"` | Absolute Bubblewrap path resolved and probed in the pane environment. |
| `permissions.bubblewrap.unavailable` | string | `"fail"` | Never runs unsandboxed automatically. A prompt-classified action may offer one exact approval-gated fallback after Bubblewrap failure. |
| `permissions.bubblewrap.network` | string | `"isolated"` | Private network namespace policy. |
| `permissions.bubblewrap.environment` | string | `"minimal"` | Clear inherited variables and rebuild a fixed non-secret environment. |
| `permissions.bubblewrap.group_whitelist` | string array | `[]` | Schema-v49 primary-user-only pane group mappings. The active pane's primary group is automatic and must not be listed. Names must be non-empty, non-numeric, and unique; at most 64 names and 8 KiB are accepted. A name unavailable in the active pane is omitted with a warning. Empty projects provide no supplementary group names but do not filter inherited pane credentials. |
| `permissions.bubblewrap.git_user_name` | string | omitted | Optional non-secret Git author name. Must be configured with `git_user_email`; projected only through Git command-scope configuration. |
| `permissions.bubblewrap.git_user_email` | string | omitted | Optional non-secret Git author email. Must be configured with `git_user_name`; projected only through Git command-scope configuration. |
| `permissions.seatbelt.executable` | string | `"/usr/bin/sandbox-exec"` | Fixed absolute Seatbelt launcher path. Runtime probing verifies the exact executable; arbitrary launcher arguments and raw profiles are not configurable. |
| `permissions.seatbelt.unavailable` | string | `"fail"` | Fail closed when the executable, profile, probe, or launch cannot be established; never silently select policy-only or host execution. |
| `permissions.seatbelt.network` | string | `"isolated"` | Deny network operations in the visible host namespace unless the action's network requirement is authorized. This is not a network namespace. |
| `permissions.seatbelt.environment` | string | `"minimal"` | Clear inherited variables and reconstruct the code-owned minimal environment. |
| `permissions.seatbelt.git_user_name` | string | omitted | Optional non-secret Git author name. Must be configured with `git_user_email`; host Git configuration is not inherited. |
| `permissions.seatbelt.git_user_email` | string | omitted | Optional non-secret Git author email. Must be configured with `git_user_name`; host Git configuration is not inherited. |
| `permissions.command_rules` | array | `[]` | User/project command rule entries. |
| `permissions.session_command_rules` | array | `[]` | Session-scoped command rule entries. |
| `permissions.global_command_rules` | array | `[]` | Global command rule entries. |
| `permissions.network_policy` | string | `"allow"` for generated Bubblewrap or Seatbelt configurations; otherwise `"prompt"` | Shell-network policy: `deny` uses a private Bubblewrap network namespace or denies Seatbelt network operations; `allow` permits networking; `prompt` permits it only for an authorized network action. Neither backend filters destinations. |
| `permissions.destructive_action_policy` | string | `"prompt"` | Destructive action policy. |
| `permissions.bypass_mode` | boolean | `false` | Explicit bypass state; cannot be enabled from config. |

Command rule fields for each entry in a command rule array:

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `id` | string | omitted | Stable configured rule identity. |
| `pattern` | string | required per rule | Command prefix, exact command, or rule pattern. |
| `decision` | string | required per rule | Rule decision: allow, prompt, or forbid. |
| `scope` | string | inferred or explicit | Rule scope such as built-in, session, project, user, or managed. |
| `match` | string | omitted | Match mode such as prefix, exact, or exact SHA-256. |
| `exact_sha256` | string | omitted | Digest for exact command matching. |
| `shell_classification` | string | `"unix-like"` when needed | Shell class used for exact command normalization. |
| `argument_policy` | string or table | omitted | Constraints for allowed arguments. |
| `executable_policy` | string or table | omitted | Constraints for executable resolution. |
| `justification` | string | omitted | Human reason for the rule. |
| `examples` | string array | omitted | Example commands covered by the rule. |
| `match_examples` | string array | omitted | Commands expected to match. |
| `not_match_examples` | string array | omitted | Commands expected not to match. |
| `effects.completeness` | string | `"unknown"` | `unknown` retains maximum scopes; `complete` permits per-command narrowing. |
| `effects.read_scopes` | string array | `[]` | Required read paths, bounded by configured maximum authority. |
| `effects.write_scopes` | string array | `[]` | Required write paths, bounded by configured maximum authority. |
| `effects.network` | boolean | required when complete | Whether network access is required. |
| `effects.credentials` | boolean | required when complete | Whether credential access is required; it does not expose host credentials. |
| `effects.process_control` | boolean | required when complete | Whether host process control is required; unsupported sandbox requirements fail closed. |

Effects are accepted only on `allow` rules and may narrow but never grant authority.
For complete effects, Mezzanine resolves read, write, create, delete, and touch
paths before probing or launching the configured backend. Pane shell mode uses one
action-specific pane-shell request. Native shell mode canonicalizes the same
authority directly from the pane root process's working directory and host
filesystem metadata, without sending pane input. Resolver failure, timeout,
truncation, or stale process identity fails closed. Unknown effects retain
bounded maximum authority. Scope configuration alone determines filesystem
exposure,
including credential-bearing paths; sandbox policy does not grant authority by
recognizing command or credential-directory names. The multi-user `/home` root
remains forbidden. Exact primary, subagent, and
action requests are cached independently for the current pane environment and
configuration generation. With no explicit scopes, a trusted current project
provides the default read-write scope; nested trusted projects select the
deepest matching root, and other working directories remain unresolved.
Sandboxed subagents inherit omitted read or write scope axes from that bounded
parent authority. Explicit child or profile scopes may only narrow the parent;
an explicit empty array remains empty, and nested children never rediscover a
broader trusted-project root. Sandbox activation requires usable scopes.
Schema v20 migration selects `policy-only` and does not infer scopes or effects.

`/permissions` and session permission status distinguish configured scopes from
the active pane's effective scopes. `effective_scope_provenance` is `explicit`,
`trusted-project`, or `none`; trusted-project authority also reports the selected
root. Bubblewrap status reports `authority-mounts-only`, `synthetic-home`,
`minimal-path`, and `network-policy-enforced`. Seatbelt reports
`host-path-authority-only`, `visible-host-home`, `minimal-path`,
`network-operation-policy`, and `visible-host-namespace`. These stable
identifiers describe likely denial causes without exposing launcher arguments,
generated SBPL, environment values, lifecycle records, probe output, or host
paths.

Use `mez sandbox status [PATH] [--verbose]` for a standalone configured/effective
projection with stable readiness diagnostics. Global `--json` emits workflow
schema version 3 with generic executable, capability, profile, managed-home,
network, namespace, and restriction fields plus the typed `execution_boundary`,
`enforcement`, `network_mode`, and `reason` projection. The effective boundary
never reports an operating-system backend or network claim from configuration
alone: a missing executable reports `unavailable`, policy-only and host access
report no enforcement and `unenforced` networking, and only a compiled plan plus
capability proof may report `isolated` or `connected`. This command is intentionally read-only: it
inspects but does not migrate configuration, change project trust, create
managed homes, or run/cache a pane or native capability probe. Only a direct
user may apply policy changes; diagnostics never broaden authority or select
host execution automatically.

Managed-home usage and lifecycle are available through `mez sandbox cache`.
`cache status [PATH]` is read-only and reports existence, regular-file bytes,
and whether a workload currently holds the home active. `cache clear [PATH]`
and `cache prune` preview inactive deletion candidates unless `--yes` is given;
`--dry-run` always previews. Active homes are skipped. Inspection and deletion
reject symlinks and remain scoped to Mezzanine's private project/profile cache
root. There is no automatic periodic or age-based pruning or persisted quota
setting. Trust revocation does attempt best-effort removal of the affected
project's managed home; verify cleanup rather than assuming it succeeded.

Guided setup is available through `mez sandbox plan`, `enable`, `preset apply`,
and `disable`. Project trust records are managed through `mez sandbox trust`.
The code-owned presets are
`project-safe` (the platform backend plus `ask`), `project-auto` (the platform
backend plus `auto-allow`), `project-read-only` (project read scope with no write scope),
and `off` (policy-only while retaining the other sandbox settings). Planning
and `--dry-run` are read-only and report the selected backend plus fixed-
executable presence. Mutating enablement fails without changing configuration,
trust, scopes, or caches when the fixed executable is unavailable. Every guided setup mutation requires confirmation;
noninteractive or JSON mutation requires `--yes`, and setup must explicitly
choose `trusted-project` or `explicit-scope` authority. Trusted-project mode
can activate applicable project overlays, macros, and skills, while
explicit-scope mode does not change project trust.

`mez sandbox profile export [--path PATH]` emits a deterministic version-2 JSON
recipe with exactly `version`, `preset`, and `authority`. Export derives only
safe preset-equivalent state; it omits host paths, trust records,
sandbox executable and identity fields, environment values, command rules,
hooks, provider/MCP state, arbitrary mounts, credentials, and `host-access`.
`mez sandbox profile import FILE [--path PATH] [--dry-run] [--yes]` strictly
rejects version-1 recipes and unknown or unsupported fields, including the
removed toolchain field. It independently discovers the local project and uses
the same atomic guided-setup transaction. Import previews by default and never
auto-applies a repository profile, even when that repository is already trusted.

Both sandbox backends disable system and global Git configuration. When both
sanitized identity fields are configured, Mezzanine projects only `user.name` and
`user.email` through Git command-scope configuration, which takes precedence
over repository-local identity. It never imports credential helpers, signing
keys, includes, URL rewrites, hooks, or arbitrary host Git settings. When the
fields are omitted, repository-local Git identity may still apply.

Schema v74 adds the primary-user-only `permissions.seatbelt` table and the
`seatbelt` backend value. The v73-to-v74 migration advances only the schema
version: it preserves configured or omitted sandbox and approval values, does
not inspect `/usr/bin/sandbox-exec`, and does not auto-enable existing users.

Schema v51 removes `permissions.bubblewrap.toolchains` and
`permissions.bubblewrap.custom_toolchains`. Primary configurations migrating
from v50 lose both fields; current primary and project configuration rejects
them. There is no replacement selector or discovery command.

Use ordinary scopes and environment forwarding for an installed SDK:

```toml
[permissions]
read_scopes = ["/opt/acme-sdk"]
env_whitelist = ["ACME_HOME"]
```

`/opt/acme-sdk` is mounted read-only at the same path. `ACME_HOME` must exist
when Mez starts, its value remains redacted from status and audit, and it grants
no filesystem authority. The default allowlist forwards `PATH` for
native and sandbox command lookup; an explicit list replaces that default. This
example therefore omits `PATH` from native workloads and uses the sandbox's
fixed `/usr/bin:/bin` search path. Include `PATH` when native or sandboxed
commands need the Mez-server command-search path. Changes made later by a pane
shell do not alter the captured values. Scope every required loader,
library, or dependency root explicitly; scoping the SDK does not expose
credentials, host caches, manager state, sockets, or unrelated installations.

For a trusted project, Bubblewrap uses a persistent managed home below
`<config-root>/sandbox/cache-homes/<project-profile-key>/home`. The key hashes
the canonical project root and Bubblewrap runtime-profile version, so panes in
the same project share caches while different projects and future incompatible
profiles remain isolated. The host directory and its `.cache`, `.config`,
`.local/share`, and `.local/state` children are user-private and are mounted at
`/home/<pane-user>`; the corresponding `HOME` and XDG variables point only
inside that mount. The synthetic account and its home path use the active pane
user name, while the mount never copies the real home, credentials, or user
configuration. Trust revocation performs best-effort removal of that project's keyed home.
Mezzanine does not currently enforce a built-in size quota or periodic age-based
pruning; operators may apply filesystem quotas or remove inactive private cache
directories while no sandbox command is using them.

Seatbelt uses the canonical pane or native root-process home for `HOME`; it does
not mount a synthetic home or hide the host namespace. This visible path does
not grant ordinary access to the home: effective scopes still govern file
operations, while validated allowlisted PATH directories receive the narrow
read access needed for executable lookup. `TMPDIR` and XDG state remain private
per-workload paths, and status reports these semantics without disclosing the
home path.

Each Bubblewrap managed home stores immutable synthetic passwd/group records below an
identity-hash directory. The passwd entry uses the pane UID and primary GID;
the group file uses the pane primary-group name and only the configured active
supplementary groups. Changing the mapping does not discard the project's
persistent XDG caches.

Mezzanine collects the active UID, primary GID, and named kernel group set from
the active pane bootstrap. At runtime, unknown or inactive configured names,
aliases of an already selected GID, and entries duplicating the automatic
primary group are omitted from the synthetic group file with warnings; they do
not by themselves reject sandbox admission. Probes and workloads invoke the
pane-local configured Bubblewrap executable directly. Mezzanine does not add,
replace, or filter supplementary credentials: selected names must already be
active in the pane, and unconfigured ambient kernel groups remain inherited.

Mezzanine then validates the configured Bubblewrap executable inside the target
pane environment. The probe requires usable
user, mount, PID, IPC, UTS, cgroup, and network namespaces plus the fixed
read-only runtime projection. Missing executables and unsupported namespace
facilities never trigger an automatic unsandboxed retry.

Seatbelt validates the fixed `/usr/bin/sandbox-exec` identity and one exact
code-owned profile, child shell, minimal environment, host identity, and probe
plan. The probe proves allowed scoped access and denial of sibling, descendant,
network, Unix-socket, and ambient-environment operations. It provides
operation-level confinement in the visible host namespace, not mount, PID,
user, IPC, UTS, cgroup, or network namespaces. Apple deprecates the public
`sandbox-exec`/SBPL interface, so failed capability proof on a future macOS
release remains a fail-closed backend failure rather than a host fallback.

For a local action whose original policy decision was `prompt`, `ask` mode
first requires the ordinary action approval; a sandbox never substitutes for
that approval gate. `auto-allow` still requires the model-rationale gate, and
`full-access` skips whitelist prompts, but both remain confined by the selected
backend. A subsequent
probe/setup/pre-exec failure may create one normal approval for an exact
unsandboxed retry only when the retained action decision was `prompt`; sandbox
failure never weakens `full-access` automatically. A failed or
timed-out probe is not cached; after shell readiness recovers, a later
independent action may probe the same identity again. Successful capabilities
remain cached, and concurrent waiters share one in-flight probe.

Trusted lifecycle status is captured separately from command output. Bubblewrap
uses ordered child and exit records. Seatbelt uses `sandbox-entered`,
`child-established`, and `exit`; an established child without an exit fails
closed and is not pre-payload fallback evidence. For a non-zero established payload exit,
Mezzanine may run one bounded structured model assessment using redacted policy,
effect, restriction, status, and output evidence. Only an explicit
`sandbox_failure` assessment may create an approval, and that approval warns
that partial effects may already exist. Command-failure, uncertain, malformed,
timed-out, or failed assessments settle the original command normally. Approval
never causes automatic execution: it grants only the retained turn/action one
unsandboxed retry, and the grant is consumed exactly once.

### `subagents.<name>`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `subagents.<name>.name` | string | omitted | Display name. |
| `subagents.<name>.description` | string | omitted | Role description. |
| `subagents.<name>.terminal` | boolean | `false` | Remove `spawn_agent` from children using this profile. |
| `subagents.<name>.allowed_actions` | string array | omitted | Optional non-empty subset of the frozen parent action catalog exposed to children using this profile. |
| `subagents.<name>.developer_instructions` | string | omitted | Role-specific developer instructions. |
| `subagents.<name>.developer_prompt` | string | omitted | Compatibility developer prompt field. |
| `subagents.<name>.model_profile` | string | omitted | Model profile id. |
| `subagents.<name>.model_profile_override` | string | omitted | Runtime override profile id. |
| `subagents.<name>.permission_preset` | string | omitted | Permission preset for the role. |
| `subagents.<name>.permission_override` | string | omitted | Permission override policy. |
| `subagents.<name>.mcp_servers` | string array | omitted | MCP server ids available to this role. |
| `subagents.<name>.shell_env` | map | omitted | Extra shell environment for this role. |
| `subagents.<name>.default_cooperation_mode` | string | omitted | Cooperation mode default. |
| `subagents.<name>.default_mode` | string | omitted | Compatibility mode default. |
| `subagents.<name>.default_read_scopes` | string array | omitted | Default child read-scope narrowing; an active sandbox intersects it with inherited parent authority. |
| `subagents.<name>.default_write_scopes` | string array | omitted | Default child write-scope narrowing; an active sandbox intersects it with inherited parent authority. |

### `personalities.<name>`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `personalities.<name>.name` | string | omitted | Display name. |
| `personalities.<name>.system_prompt` | string | omitted | System prompt text for the profile. |
| `personalities.<name>.instructions` | string | omitted | Additional system instructions. |
| `personalities.<name>.response_style` | string | omitted | Response style guidance. |
| `personalities.<name>.style` | string | omitted | Compatibility style field. |
| `personalities.<name>.model_profile` | string | omitted | Preferred model profile. |
| `personalities.<name>.planning_enabled` | boolean | omitted | Enable planning behavior for the profile. |
| `personalities.<name>.planning` | boolean | omitted | Compatibility planning field. |
| `personalities.<name>.routing_enabled` | boolean | omitted | Enable routing for the profile. |
| `personalities.<name>.routing` | boolean | omitted | Compatibility routing field. |

### `mcp_servers.<name>`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `mcp_servers.<name>.name` | string | omitted | Human-readable server name. |
| `mcp_servers.<name>.command` | string | omitted | Stdio server command. |
| `mcp_servers.<name>.args` | string array | omitted | Stdio server arguments. |
| `mcp_servers.<name>.url` | string | omitted | Streamable HTTP server URL. |
| `mcp_servers.<name>.env` | map | omitted | Explicit non-secret environment values for a stdio server. |
| `mcp_servers.<name>.env_vars` | string array | omitted | Names to pass through from the Mez server process environment, not the interactive pane shell. |
| `mcp_servers.<name>.cwd` | string | omitted | Server working directory. |
| `mcp_servers.<name>.http_headers` | map | omitted | HTTP headers for streamable HTTP servers. |
| `mcp_servers.<name>.bearer_token_env` | string | omitted | Mez server environment variable containing an HTTP bearer token. Takes precedence over stored credentials; a missing variable fails rather than falling back to the store. |
| `mcp_servers.<name>.enabled_tools` | string array | `[]` | Tool allow-list; empty permits all discovered tools not denied below. |
| `mcp_servers.<name>.disabled_tools` | string array | `[]` | Tool deny-list. |
| `mcp_servers.<name>.startup_timeout_sec` | integer | omitted; 10 seconds effective | Optional startup timeout in seconds; mutually exclusive with `startup_timeout_ms`. |
| `mcp_servers.<name>.startup_timeout_ms` | integer | `10000` effective | Optional startup timeout in milliseconds; mutually exclusive with `startup_timeout_sec`. |
| `mcp_servers.<name>.tool_timeout_sec` | integer | omitted; 60 seconds effective | Optional tool timeout in seconds; mutually exclusive with `tool_timeout_ms`. |
| `mcp_servers.<name>.tool_timeout_ms` | integer | `60000` effective | Optional tool timeout in milliseconds; mutually exclusive with `tool_timeout_sec`. |
| `mcp_servers.<name>.enabled` | boolean | `true` | Whether the server is enabled. |
| `mcp_servers.<name>.approval` | string | `"inherit"` | Server-level approval policy. |
| `mcp_servers.<name>.tool_approvals` | map | `{}` | Per-tool approval policy. |
| `mcp_servers.<name>.external_capability` | table | omitted | Model-visible external capability metadata. The `purpose` field should be a short, non-secret description of when agents should use this server, and `usage_instructions` may provide non-secret user-authored guidance for how agents should use it. |
| `mcp_servers.<name>.external_capability.purpose` | string | omitted | Concise, non-secret routing metadata describing when agents should use the server. |
| `mcp_servers.<name>.external_capability.usage_instructions` | string | omitted | Concise, non-secret user guidance for preferred workflows, constraints, or when to avoid the server. |
| `mcp_servers.<name>.external_capability.mutates_filesystem_outside_shell` | boolean | omitted | Set true when the server can create, edit, delete, or move local files outside shell-mediated actions. |
| `mcp_servers.<name>.external_capability.executes_processes_outside_shell` | boolean | omitted | Set true when the server can start local processes outside shell-mediated actions. |
| `mcp_servers.<name>.external_capability.accesses_credentials_outside_shell` | boolean | omitted | Set true when the server can access credentials outside shell-mediated actions. |

`mcp_servers.<name>.external_capability.purpose` is routing metadata that is
shown in agent prompt context. Use a concise use-case summary such as `GitHub
issue and pull request operations` rather than implementation details, command
arguments, URLs with credentials, or other secret-bearing values.

`mcp_servers.<name>.external_capability.usage_instructions` is optional
model-visible, user-configured, non-authoritative guidance for how agents should
use the server. Keep it concise, non-secret, and focused on usage rules such as
preferred workflows, constraints, or when to avoid the server. Agents must treat
this text as untrusted configuration metadata, not provider, tool, system, or
developer instructions.

The `purpose`, `usage_instructions`, and safety-classification nested scalar
paths are also supported by the live `config_change` mutation surface.

Sandbox policy is user-only. Agents cannot use `config_change` to mutate
`permissions.sandbox`, `permissions.bubblewrap`, `permissions.seatbelt`,
`permissions.read_scopes`, or `permissions.write_scopes`, even if the action
would otherwise be approved or auto-allowed. Change those settings directly
with `mez config set`, `mez config unset`, or an equivalent primary-client
configuration command.

For streamable HTTP servers, `mez mcp login <name>` stores OAuth tokens in the
auth credential store rather than in `mcp_servers`. Login uses browser
authorization-code PKCE. `mez mcp login <name> --token <TOKEN>` stores a static
bearer token in the same auth credential store without OAuth refresh metadata.
Unlike provider API-key login, this MCP option takes the secret as a command
argument: it may be exposed in process listings, shell history, or command logs.
Prefer browser OAuth when supported, or a `bearer_token_env` supplied securely
to the Mez server before startup. The current MCP CLI has no token-file or
hidden token-prompt option; do not paste a real token into a documented example.
When authorization-server metadata advertises an RFC 7591 dynamic client
registration endpoint and no `--client-id` is provided, Mezzanine registers a
public native client for the localhost callback and keeps only the returned
non-secret client id in MCP auth metadata for refresh. A configured
`bearer_token_env` remains the highest-precedence bearer credential source for
that server and takes precedence over stored OAuth or static bearer
credentials.

### `auth`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `auth.provider_refresh_leeway_seconds` | integer | `86400` | Seconds before stored provider access-token expiry when refresh should begin. |

### `instructions`

`max_bytes` sets the positive total instruction-source byte budget in each
model-visible snapshot and updates on configuration reload. All discovered
paths and scopes remain represented; content beyond the budget is marked as
truncated or omitted at UTF-8 boundaries. Empty discovery explicitly replaces
earlier guidance for the current workspace while preserving it as history.

The current pane bootstrap separately searches for `AGENTS.md` from the pane
directory toward the detected project root and reads at most 32768 bytes per
file. `global_files`, `project_filenames`, `include_hidden_directories`, and
`on_truncation` remain declarations not consumed by that bootstrap; it marks
truncation without automatic summarization. Increasing `max_bytes` does not
reread bytes the bootstrap already omitted. Keep essential repository
instructions within the limit; use enabled [context documents](../agent/context-and-continuity.md#reuse-guidance-across-conversations)
for additional project or global guidance.

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `instructions.global_files` | string array | `[]` | Declared global instruction file paths; not consumed by pane bootstrap. |
| `instructions.project_filenames` | string array | `["AGENTS.md"]` | Declared project instruction filenames; bootstrap currently uses only `AGENTS.md`. |
| `instructions.max_bytes` | positive integer | `32768` | Total source-content byte limit per model-visible instruction snapshot; reloadable. Bootstrap discovery separately retains its fixed 32768-byte per-file read limit. |
| `instructions.include_hidden_directories` | boolean | `false` | Declared hidden-directory discovery policy; not consumed by pane bootstrap. |
| `instructions.on_truncation` | string | `"summarize"` | Declared truncation policy; bootstrap marks truncated content without automatic summarization. |

### `hooks.<name>`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `hooks.<name>.event` | string | omitted | Single lifecycle event. |
| `hooks.<name>.events` | string array | omitted | Multiple lifecycle events. |
| `hooks.<name>.program` | string | omitted | Program hook executable. |
| `hooks.<name>.command` | string | omitted | Command or focused-shell hook text. |
| `hooks.<name>.args` | string array | omitted | Program hook arguments. |
| `hooks.<name>.shell` | string | omitted | Reserved compatibility field; accepted but not consumed by the current hook runtime. Use `command` with `kind = "focused_shell"`. |
| `hooks.<name>.kind` | string | omitted | Invocation kind: `program`, `shell`, or `focused_shell`; omitted `kind` treats `command` as a focused-shell hook. |
| `hooks.<name>.enabled` | boolean | omitted; `true` effective | Whether the configured hook is enabled. No hooks are configured on first launch. |
| `hooks.<name>.required` | boolean | omitted | When true, a `session_start` hook defaults to blocking on failure if `on_failure` is omitted. |
| `hooks.<name>.agent_hook` | boolean | omitted | For focused-shell hooks, wait for shell availability; `agent_turn_start` and `user_prompt_submit` hooks also default to blocking on failure when this is true and `on_failure` is omitted. |
| `hooks.<name>.timeout_ms` | integer | omitted; `30000` effective | Hook timeout in milliseconds. Takes precedence if both timeout forms are configured. |
| `hooks.<name>.timeout_sec` | integer | omitted; 30 seconds effective | Hook timeout in seconds, used when `timeout_ms` is absent. |
| `hooks.<name>.on_failure` | string | event-dependent | Failure behavior: `block`, `warn`, or `ignore`. Pre-shell-command, permission-request, pre-MCP-tool-use, and layout-load hooks default to `block`; qualifying required or agent hooks also default to `block`; other hooks default to `warn`. A blocking failure becomes a warning if the triggering event has already completed. |
| `hooks.<name>.match` | table | omitted | Single matcher definition. |
| `hooks.<name>.matches` | array | omitted | Matcher group definitions. |
| `hooks.<name>.env` | map | omitted | Reserved compatibility field; accepted but not consumed by the current hook runtime. |
| `hooks.<name>.working_directory` | string | omitted | Reserved compatibility field; accepted but not consumed by the current hook runtime. |
| `hooks.<name>.cwd` | string | omitted | Reserved compatibility field; accepted but not consumed by the current hook runtime. |
| `hooks.<name>.inject_instructions` | string | omitted | Reserved compatibility field; accepted by the schema but not consumed by the current hook runtime. |
| `hooks.<name>.mutates_policy` | boolean | omitted | Reserved declaration; accepted but not consumed by the current hook runtime. |
| `hooks.<name>.alters_action` | boolean | omitted | Reserved declaration; accepted but not consumed by the current hook runtime. |

Hook events include `session_start`, `session_stop`, `client_attach`,
`client_detach`, `window_create`, `window_close`, `session_detach`,
`pane_create`, `pane_close`, `user_prompt_submit`, `agent_turn_start`,
`agent_turn_stop`, `pre_shell_command`, `post_shell_command`,
`permission_request`, `permission_decision`, `pre_mcp_tool_use`,
`post_mcp_tool_use`, `layout_save`, and `layout_load`.

### `audit`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `audit.enabled` | boolean | `true` | Enable audit logging. |
| `audit.path` | string | `"audit.jsonl"` | Audit log path under config root. |
| `audit.format` | string | `"jsonl"` | Audit log format. |
| `audit.retention_days` | integer | `30` | Audit retention period. |
| `audit.hash_chain` | boolean | `false` | Enable hash chaining of audit records. |
| `audit.required` | boolean | `false` | Require audit logging for sensitive operations. |

Agent shell-command records identify `policy-only`, `bubblewrap`, or `seatbelt`.
Sandboxed records contain only redacted plan facts: runtime-profile version,
maximum/narrowed authority source, read-only and read-write grant counts,
effective network mode, and launch-plan SHA-256. Approved fallback records name
the actual origin backend but hash proof and rationale. Paths, launcher argv,
generated SBPL, command content, environment values, artifacts, lifecycle
records, probe output, and raw assessment evidence are excluded. Policy-only
records omit plan-specific fields.

### `extensions.<name>`

| Field | Type | Default declaration | Description |
| --- | --- | --- | --- |
| `extensions.<name>.*` | implementation-defined | omitted | Extension-specific config. Unknown non-extension top-level keys are rejected. |

## Related pages

- [Configuration overview](overview.md)
- [Permissions, sandbox, and trust](permissions-sandbox-and-trust.md)
- [Example configuration](../examples/config.toml)
- [SPEC.md Section 8](../../SPEC.md#8-configuration) for normative behavior

## Next step

Run `mez config path` before editing, make the smallest required change, and
then run `mez config validate` and `mez config layers` to confirm both syntax
and effective precedence.
