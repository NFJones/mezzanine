# Repository Guidelines

## Project Structure & Module Organization
Mezzanine is a Rust 2024 workspace with a virtual repository root;
the `crates/mezzanine` product package builds the `mez` binary. Keep
user-visible behavior aligned with `SPEC.md`.

- `SPEC.md`: normative behavior for the multiplexer, agent harness,
  configuration, protocol, and security posture.
- `AGENTS.md`: repository workflow and implementation guidance for agents.
- `Cargo.toml` and `Cargo.lock`: virtual-workspace metadata and the shared
  dependency lockfile.
- `Justfile`: local development command entry points.
- `crates/mezzanine/src/main.rs`: thin binary entry point for `mez`.
- `crates/mezzanine/src/lib.rs`: deliberately narrow product library root.
- `crates/mezzanine/src/*.rs`: crate roots plus single-file product modules.
- `crates/mezzanine/src/<subsystem>/mod.rs`: roots for product subsystem
  modules, including CLI, config, control, host, integrations, protocol,
  runtime, security, storage, and UI.
- `crates/mezzanine/src/<subsystem>/*.rs`: focused components that implement
  decomposed subsystem behavior behind the subsystem `mod.rs` facade.
- Product subsystem modules are adapters and application composition. Import
  lower-crate contracts directly rather than forwarding them through product
  compatibility exports.
- `crates/mezzanine/src/<subsystem>/tests/`: purpose-named test modules grouped
  by production behavior or domain and connected with true Rust `mod`
  declarations. Do not flatten test files with `include!` or use numbered
  chunk names such as `part_01.rs`.
- Shared test fixture modules should contain only helpers used by at least two
  test owners and should use the narrowest practical visibility. Keep
  one-consumer setup beside its owning tests, preserve test function names
  during structural moves, and generally keep leaf test modules around
  300–1,500 lines. Split files over roughly 2,000 lines at a meaningful
  behavioral boundary instead of adding sequence suffixes.
- `docs/examples/config.toml`: minimal example configuration aligned with the
  generated defaults.
- `target/`: generated Cargo build output; do not edit or commit files from it.

### Workspace crates

Each package lives at `crates/<package>/`. See the
[workspace architecture](docs/contributing/architecture.md) for ownership
boundaries and dependency direction.

| Package                 | Purpose                                                                                                         |
| ----------------------- | --------------------------------------------------------------------------------------------------------------- |
| `mezzanine`             | Builds the `mez` binary and owns runtime composition, concrete product adapters, and product tests.             |
| `mez-core`              | Stable identifiers and low-dependency shared contracts.                                                         |
| `mez-terminal`          | Single-pane terminal parsing, screen state, scrollback, styles, and width handling.                             |
| `mez-mux`               | Agent-independent multiplexer domain: sessions, panes, windows, layouts, PTYs, input, and presentation.         |
| `mez-agent`             | Provider-independent agent harness: MAAP, context, request shaping, deterministic policy, and scheduling.       |
| `mez-presentation`      | Pure terminal and agent rendering: shared composition, diff cleanup, and detached streaming projection.         |
| `mez-terminal-host`     | Local terminal I/O, presentation modes, output pacing, and clipboard adapters.                                  |
| `mez-host-platform`     | Native host operations such as locks, boot-scoped clocks, sleep inhibition, executable probes, and child waits. |
| `mez-wire`              | Bounded wire framing and strict JSON decoding that rejects duplicate keys.                                      |
| `mez-control-wire`      | Inert control protocol codecs for requests, initialization, and visible-event notifications.                    |
| `mez-view-wire`         | Inert terminal-view codecs for styles, cells, and output modes.                                                 |
| `mez-client`            | Negotiated Iroh transport, control exchanges, and event decoding.                                               |
| `mez-http`              | Bounded, pooled HTTP transport.                                                                                 |
| `mez-inference`         | Provider-specific inference wire formats, exchange execution, and the inference driver contract.                |
| `mez-mcp-transport`     | Bounded MCP exchanges over HTTP and stdio.                                                                      |
| `mez-sqlite`            | Shared private SQLite lifecycle and durability primitives, without product schemas.                             |
| `mez-snapshot-store`    | Session snapshot encoding, private publication, index repair, and checked restore input.                        |
| `mez-transcript-store`  | Private transcript and archive storage, prompt history, receipts, and saved-session catalogs.                   |
| `mez-usage-store`       | Durable usage accounting, budget and expense transactions, and reporting.                                       |
| `mez-mmp-custody-store` | Transactional message custody and bounded recovery for the Mezzanine Messaging Protocol (MMP).                  |
| `mez-context-store`     | Persisted user-owned context documents and deterministic inclusion rules.                                       |
| `mez-config`            | Pure configuration documents and validation.                                                                    |
| `mez-settings`          | Pure rules for editor, frame, and theme settings.                                                               |
| `mez-managed-handoff`   | Value-only lifecycle for managed interactive-shell handoffs.                                                    |
| `mez-harness-install`   | Shared checked transactions for harness installation.                                                           |
| `mez-harness-claude`    | Compiled Claude harness artifacts.                                                                              |
| `mez-harness-adapters`  | Compiled vendor harness catalog, frozen predecessor history, and bundled artifacts.                             |

## Build, Test, and Development Commands
- Always wrap tests in a 120 second `timeout` or greater to check for hangs.
- Always run `cargo test` qith the `--quiet` opt to reduce output volume.
- `just`: build all targets and features in release mode.
- `just build`: build all targets and features in debug mode.
- `just build-release`: build all targets and features in release mode.
- `just run -- <args>`: run the release `mez` binary with arguments.
- `just check`: run `cargo check --all-targets --all-features`.
- `just fmt`: apply Rust formatting with `cargo fmt --all`.
- `just clippy`: run clippy for all targets/features with warnings denied.
- `just test`: run `cargo test --all-targets --all-features`.
- `just clean`: remove Cargo build artifacts.
- `just help`: list available recipes.

## Coding Style & Naming Convention Requirements
- Rust edition is 2024; follow standard `rustfmt` defaults (4-space indentation, line-wrapping via rustfmt).
- Module and file names are `snake_case` (for example,
  `crates/mezzanine/src/modules/raw.rs`); config module types are lowercase
  (for example, `raw`, `mez`).

## Maintainability & Documentation Standards
- mezzanine is compatible with both Linux ad MacOS.
- New or substantially changed modules should include a full module-level comment describing purpose, boundaries, and key invariants.
- Major architectural components should have long form comments explaining their purpose and how they relate to other architectural components.
- Public and private Rust items (`pub` structs/enums/traits/functions/methods) should have rustdoc comments describing behavior, inputs/outputs, and error conditions.
- Prefer small, composable functions; split logic that combines parsing, business rules, and I/O into clearer units.
- Avoid hidden global coupling; pass dependencies explicitly where practical.
- Do not use `unwrap`/`expect` in production paths unless the invariant is documented and intentional.
- Add context to propagated errors so failures are diagnosable in logs and tests.
- New behavior should include tests for the happy path and at least one edge or failure case.
- Bug fixes should include a regression test that fails before the fix and passes after.
- Behavior/config changes must update related documentation and examples (`README.md` (only very high level changes are required here), `SPEC.md`, `docs/examples/config.toml`, manual documentatio in `docs/`) in the same change. Never update `AGENTS.md` unless specifically directed to do so by the user.
- All tests should have a long form docstring to explain what is being tested and why.
- Unless specifically instructed, do not maintain backwards compatibility with prior versions of this software. Deprecated code and modules should be removed. Bias towards data migration instead.
- The config schema must be versioned and you must provide a migration for config items which are added, renamed/moved or deleted from the schema using conventions established in `SPEC.md`.
- Commit changes at major sequence points with long form commit messages to describe what has changed.
- When working on a research or planning task, document your results as research memories using the appropriate action. If such an action does not exist, save results to a doc in `docs/reference/`.
- When working on very large multi-phase refactors, keep plans up to date with progress notes throughout the refactor.
- Never stage or commit documents contained in `docs/reference/`. They are for local use only.
- When decomposing a module into multiple compilation units, prefer to create a `mod.rs` in the module directory rather than leaving a `<mod_name>.rs` source in the parent directory.

## Testing Requirements
- Use `just check` for fast type-checking while developing.
- All changes must pass `just fmt`, `just clippy`, and `just test` before handoff.
- Prefer end-to-end coverage for feature changes whenever possible.
- Only gate on tests which can actually be run on the current machine.
- Do not add requirements to issues which cannot be satisfied autonomously on the local machine.

## Commit & Pull Request Requirements
- Commit messages in history are short, imperative, sentence case, and often end with a period (e.g., “Update pyo3 to latest release and fix compilation issues.”). Keep new commits consistent.
- PRs should include a clear summary, test commands/results, and any config changes. Add docs updates in `README.md` or `SPEC.md` when behavior changes.
- When adding new behaviors, ensure that they do not violate the requirements in `SPEC.md`.
- Always commit your changes at the end of a turn with a long-form informative message. Never skip this.

## Security & Configuration Tips
- Do not commit secrets in config files. Use `docs/examples/config.toml` as the baseline and override locally.
- Review network bind addresses and TLS settings before running in shared environments.
