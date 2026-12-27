# Development and validation

## Purpose

Set up a local contributor workflow and run the repository's required checks
before handing off a change.

## Prerequisites

- Rust 1.95 or newer, including `rustfmt` and `clippy`.
- `just` for the repository recipes.
- GNU `timeout` available as an executable named `timeout` on `PATH`.
- Python 3 available as `python3` for managed-shell Cargo-artifact parsing and
  profiling scripts.
- Bash, Fish, Zsh, and a POSIX `/bin/sh` for managed-shell and real-PTY checks.
  The managed-shell wrapper requires Bash at `/bin/bash` or `/usr/bin/bash`,
  Fish at `/usr/bin/fish`, `/usr/local/bin/fish`, or `/opt/homebrew/bin/fish`,
  and Zsh at `/bin/zsh`, `/usr/bin/zsh`, or `/usr/local/bin/zsh`; missing
  supported shells are errors, not silent skips.
- The repository [AGENTS.md](../../AGENTS.md), which is the authoritative
  workflow and handoff guidance.

On macOS, install Homebrew coreutils and expose its GNU executable names before
running recipes or tests:

```sh
brew install coreutils fish
export PATH="$(brew --prefix coreutils)/libexec/gnubin:$PATH"
command -v timeout
timeout --version
python3 --version
```

The managed-shell wrapper itself defaults to `gtimeout` on macOS (and accepts
`TIMEOUT_COMMAND`), but wrapping only the outer command with `gtimeout` is not
sufficient: recipes and managed-shell test commands also invoke the executable
name `timeout`. A shell alias does not make that name available to child
processes. Keep coreutils' `gnubin` directory on the inherited `PATH`. Ensure
`python3` and all supported shells above are installed too; coreutils and Fish
alone do not supply every prerequisite. Linux typically supplies GNU timeout
through coreutils; install Fish and Zsh if absent.

## Supported Rust versions

The workspace minimum is Rust 1.95. All five packages inherit that requirement;
the locked Mermaid renderer packages also require 1.95. CI checks exact 1.95.0
and current stable on Linux and macOS with all-target/all-feature checking,
building, strict Clippy, tests and documentation tests. Install either toolchain
with rustfmt and Clippy; no repository toolchain override is required.

```sh
rustup toolchain install 1.95.0 --profile minimal --component rustfmt,clippy
RUSTUP_TOOLCHAIN=1.95.0 just test
```

A successful newer-compiler build does not establish compatibility with the
minimum. Record the actual compiler and operating system for local validation.

## Build and run

Run these commands from the workspace root:

```sh
just build                 # Debug build of all targets and features
just build-release         # Release build of all targets and features
just run --help            # Run the release mez binary with arguments
```

`just` without a recipe builds all workspace targets and features in release
mode. Use `just help` to list the available recipes. Keep generated output in
`target/` out of source changes and commits.

Pass Mez arguments directly after `just run`; the recipe already inserts
Cargo's `--` separator. For example, `just run config validate` runs
`cargo run -p mezzanine --release -- config validate`.

## Validate changes

Choose checks by task type and phase:

| Phase/type | Checks |
| --- | --- |
| Rust implementation iteration | Smallest relevant package/target check and focused bounded quiet regression tests. Broaden when shared contracts change. |
| Final code candidate | Applicable required CI gates: formatting, all-target/all-feature check and build, strict Clippy, workspace tests, documentation tests, and required platform/subsystem acceptance. Report unavailable checks. |
| Documentation/research/tracker-only work | Relevant artifact checks, without automatic workspace compilation. Embedded prompt changes are code inputs and need assembly/content tests. |

For example, `cargo check -p mez-agent --lib` answers a narrower iterative
question than `just check`, which checks the entire workspace and all targets
and features. A test filter narrows execution, not compilation of its test crate.
Do not run the full suite after every intermediate edit. For feature closeout,
exercise the changed user-facing path or closest faithful production-boundary
test; helper-only tests or a successful compile do not prove integration.

Reuse valid results while relevant source, configuration, and toolchain inputs
remain unchanged. An observation timeout is not proof that a build or test
stopped: inspect the existing run rather than start a duplicate. Report actual
failures and unavailable required checks separately.

Run the final code gates from the workspace root. These commands match the
[Linux and macOS CI lanes](../../.github/workflows/ci.yml):

```sh
cargo fmt --all --check
cargo check --workspace --all-targets --all-features --locked
cargo build --workspace --all-targets --all-features --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
python3 -B scripts/run-workspace-tests.py
timeout 1200s cargo test --workspace --all-features --doc --locked --quiet
```

Use `just fmt` to apply formatting when needed. The corresponding `just check`,
`just build`, `just clippy`, and bounded `just test` recipes are convenient local
entrypoints. `just test` already supplies quiet output; retain `--quiet` for
direct Cargo test commands and a timeout of at least 120 seconds for all tests.
Run the platform/toolchain matrix when available and report gaps; a single
local compiler/OS does not qualify the entire matrix. Required acceptance lanes
are defined in CI; affected-backend optional checks are described below.

For direct test commands, use the short physical temporary directory that the
`just test` recipe selects. On macOS, inherited `TMPDIR` values can exceed
Unix-domain socket path limits, and `/tmp` is a symlink to `/private/tmp`:

```sh
canonical_tmp="$(cd /tmp && pwd -P)"
TMPDIR="$canonical_tmp" timeout 120s cargo test -p mez-agent --lib --all-features --quiet semantic_apply_patch_replace_whole_file
```

Increase the timeout when compilation or the selected suite needs more time;
120 seconds is a minimum, not the expected duration of the workspace suite.

### Workspace test runner

`just test` and both GitHub Actions test matrices use the same Python runner,
with no alternate workspace-suite entry point. It builds the locked workspace
with all targets and features using Cargo's `test-opt1` profile. That profile
keeps debug assertions and overflow checks. The runner takes each harness's
working directory and environment from Cargo and uses the short physical `/tmp`.

If a cold Linux build exceeds the runner's deadline or the compiler is killed
before discovery, prebuild the same test matrix in a fresh artifact directory.
The following procedure reached named test execution with Rust 1.95.0 and two
Cargo build jobs. Run both commands from the workspace root with the same
sources and environment. If the bounded prebuild times out, first confirm it
has stopped, then resume it using the same directory and build settings.

```sh
mkdir -p target
build_dir="$(mktemp -d "$PWD/target/workspace-prebuild.XXXXXX")"
export CARGO_TARGET_DIR="$build_dir" CARGO_BUILD_BUILD_DIR="$build_dir"
export CARGO_BUILD_JOBS=2 RUSTUP_TOOLCHAIN=1.95.0
export TMPDIR="$(cd /tmp && pwd -P)"
timeout 1200s cargo test --profile test-opt1 --workspace --all-targets \
  --all-features --no-fail-fast --locked --quiet --no-run
# Run only after the prebuild succeeds.
python3 -B scripts/run-workspace-tests.py
```

Do not share the artifact directory with another checkout. When qualifying a
change that adds tests, verify the runner discovered those tests. A successful
prebuild or discovery is not a passing suite: use the runner's final result
and named outcomes. After the processes have stopped, remove the generated
build directory if no longer needed; retain failure receipts separately when
needed for diagnosis.

On Linux, the runner splits the product library into disjoint batches with up
to four six-thread harnesses and one four-thread lane, scaled down to available
CPUs. Two timing-sensitive fixtures run once, serially after the parallel phase,
with their original assertions. macOS runs the same suite serially through the
same runner. Before the macOS run, `test-managed-shell-reliability.sh --check-shells`
requires the real shell binaries without rebuilding or rerunning tests. Linux
keeps a separate serial managed-shell run alongside the parallel workspace run.
Doctests, Xvfb, and release-load jobs stay separate.

The runner requires a named outcome matching discovery for every discovered
case, including ignores. Failed jobs, malformed events, timeouts, and incomplete
censuses fail the workspace run; tests are not retried. Build and execution
share a 20-minute deadline. Elapsed-time progress on stderr marks build,
discovery, execution, verification, and cleanup. A failed or interrupted run
prints the location of its receipts under `target/`; successful runs remove
those receipts.

On interrupt, termination, hangup, or timeout, the runner stops launching work
and terminates its owned process groups. Linux also adopts and reaps orphaned
descendants, including those that start a new session, before reporting success.
macOS process-group cleanup cannot reach descendants that detach from their
group. A forced kill of the wrapper itself cannot run its cleanup handlers.

### Historical warm-profile benchmark

To reproduce the capped warm benchmark on Linux, use an isolated cache:

```sh
canonical_tmp="$(cd /tmp && pwd -P)"
TMPDIR="$canonical_tmp" timeout 1200s cargo test \
  --profile test-opt1 --target-dir target/test-profile-opt1 \
  --workspace --all-targets --all-features --no-fail-fast --locked --quiet \
  -j 8 -- --test-threads=8
```

To measure warm execution rather than compilation, first run the same Cargo
command with `--no-run` in place of `-- --test-threads=8`. Use the same Rust
toolchain, revision, selection, and thread cap for the stock comparison, using
`--profile test` and a separate target directory. Keep caches out of commits
and budget space for large debug executables and the physical temporary directory.

On one Linux reference machine with Rust 1.99.1, at `709b95b3b`, warm workspace
runs took 473.68 s stock and 186.41 s at opt-level 1 (2.54× faster in this pair).
Both finished with 11,656 passes and 103 ignores, and exact discovery matched
across all 35 targets. In the narrower product-library and two CLI targets,
stock and opt-level 1 passed in 392.89 s and 160.89 s. The line-tables-only and
opt-level 2 product runs each had a failure; their elapsed times are not
passing comparisons.

Earlier matched build-only samples at `002ad0a3e` tell a different story:
stock, line tables, opt-level 1 and opt-level 2 took 387/292/552/600 s cold and
167/75/249/290 s after the same reverse edit. Line tables reduced the current
`mez` executable from 1.51 GB to 0.57 GB (0.53 GB at opt-level 1). A separate
paired CLI probe measured stock byte copies and comparisons at roughly half a
second each, versus 6–7 ms for direct helper invocation; that probe did not
assign the remaining installer time to copying. No fixture assertions or
production profile were changed to obtain the gains.

The single Linux pair measures warm execution, not cold compilation or total
CI time. It does not establish the speedup on macOS or at the minimum Rust
version. Use stock `--profile test` for a diagnostic comparison if needed.

### Advisory runner comparison

On Linux with Rust 1.99.1 and the same locked stock binaries at `3e14fce91`,
the instrumented Cargo launch replay took 405.71 s. Splitting only the
product library into 32 disjoint batches, up to four harnesses with six
threads each, took 340.82 s. Pinned nextest 0.9.114 with eight slots took
377.33 s. Each run selected the same 35 targets and 11,759 cases, with
11,656 required passes and 103 discovery ignores. These are single-run
observations at different concurrency ceilings, not a comparison at equal
CPU budgets or a reason to change the required runner.

To reproduce the process-per-test experiment with an independently verified
copy of that nextest version on `PATH`:

```sh
canonical_tmp="$(cd /tmp && pwd -P)"
TMPDIR="$canonical_tmp" NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 \
  timeout 1200s cargo +1.99.1 nextest run --workspace --all-targets \
  --all-features --locked --offline --build-jobs 8 --test-threads 8 \
  --retries 0 --no-fail-fast --message-format libtest-json-plus
```

Prebuild with stock Cargo and use the same target directory for both runners.
Compare Cargo and nextest discovery by package, target, exact test name and
ignore status. Require exactly one successful terminal result per required
case and reject failed, missing, duplicate or unexpected results. Check the
human diagnostics for leaks separately: the experimental JSON can report a
leaky pass as `ok`, and in this pilot it omitted the terminal ignore event
for the excluded Claude vendor case. Discovery and the aggregate skip count
corroborate that exclusion; it is not a pass of the vendor lane.

The selected child, PTY and copied-helper cleanup controls passed with
private scratch, but that does not prove cleanup for every workspace fixture.
The 24-slot nextest sample failed an X11 cancellation test and is not a
passing speed comparison. These pilot measurements predate the current
workspace runner and did not qualify macOS or the full minimum-Rust matrix.
Nextest was not adopted.

Positive bootstrap fixtures must create their synthetic HOME anchors with
explicit owner-only directory permissions and synthetic private/legacy state
files with explicit owner-only file permissions. Do not assume the developer's
inherited umask removes group writes, change the parallel test process's umask,
or weaken production ownership/mode checks to admit an unsafe fixture. Test
alternate umasks only in isolated child processes; negative permission tests
must keep their deliberately unsafe nodes unchanged.

Optional real-Fish fixtures resolve a concrete installed file before launching
it. An unsearchable PATH directory alone is not evidence that Fish exists;
permission refusal for a selected file is still a test failure. Existing
optional runners treat exec NotFound, including a removed candidate or missing
interpreter, as unavailable. This discovery does not replace the required-shell
managed acceptance suite.

The optional `just test-real-bubblewrap` acceptance test requires Linux and a
working Bubblewrap environment. Run it when a change affects the real
confinement path. `just test-real-seatbelt` requires macOS and executable
`/usr/bin/sandbox-exec`; it runs the complete Seatbelt-filtered compiler,
pane/native runtime, cleanup, recovery, and product-binary capability-probe and
workload-launcher acceptance surface serially. These backend checks supplement
rather than replace the required workspace suite.

Use the repository's focused recipes for affected subsystems before the full
suite:

| Area | Focused recipe |
| --- | --- |
| Managed Bash, Fish, Zsh, or POSIX-shell startup | `just test-managed-shells` |
| Slow-test ownership or async responsiveness | `just profile-slow-tests` |
| Release-mode load and latency | `just release-load-check` or `just release-load-sweep` |
| Iroh compression behavior or performance | `just iroh-compression-bench` |
| Iroh v3 pushed-render behavior or RTT modeling | `just iroh-render-bench` |
| OpenAI cache-probe authorization, request shape, and redaction (fake transport) | `just test-openai-prompt-cache-probe` |

Wrap test-running recipes that do not supply their own timeout, including the
release-load and Iroh benchmark recipes, in `timeout` with a budget of at least
120 seconds; allow extra time for release compilation or a multi-run sweep.

For real X11 forwarding validation on Linux, install `Xvfb` and `xauth`, then
run `sh scripts/test-x11-forwarding.sh` with the physical `TMPDIR` above. The
script starts an authenticated temporary Xvfb server and runs the ignored
trusted/untrusted setup round-trip acceptance test with quiet Cargo output and
a 300-second timeout. Missing tools or X SECURITY support fail the check rather
than downgrading untrusted forwarding to trusted mode. Linux CI runs this
separate acceptance step; the ordinary workspace suite does not run the ignored
test.

For native Linux power-inhibition changes, the optional
`MEZ_REAL_LINUX_POWER_INHIBITION=1 just test-real-linux-power-inhibition`
qualifies the real systemd-logind and desktop ScreenSaver backend. It requires
a systemd host, `busctl`, accessible system and session D-Bus services, and
`DBUS_SESSION_BUS_ADDRESS`; WSL and missing services fail preflight rather than
substituting fake coverage. The script supplies a 120-second test timeout and
does not change idle settings.

`just probe-openai-prompt-cache` is a separate live-provider observation, not
part of the offline regression recipe or required suite. It sends two synthetic
requests only with `MEZ_OPENAI_CACHE_PROBE=1`, an environment-supplied
`OPENAI_API_KEY`, and `MEZ_OPENAI_CACHE_PROBE_MODEL`. It requires `curl` and
Python 3, uses only the canonical OpenAI Responses endpoint, and prints sanitized
cache-usage observations. Do not put credentials in command arguments or reports;
live requests require explicit authorization and may incur provider charges.

The release-load artifact is content-safe and report-only. Alongside the
multi-pane PTY/input/render workload, it records the fixture count and body
size plus p50/p95/p99 render latency for a retained large record-browser
overlay. The report never serializes record titles, metadata, or bodies. Use
identical worker counts and fixture sizes when comparing artifacts; the sample
is a regression signal, not a portable latency budget.

Fake-I/O attached-terminal routing tests use paused Tokio time to isolate
correctness from other test threads' CPU scheduling. Dedicated timeout tests
still verify the 250 ms per-operation deadline and accepted-input noncancellation.
An end-to-end loop can contain multiple awaited operations; that deadline is not
a whole-loop wall-clock SLA. Use controlled release-load measurements for
responsiveness qualification, not an oversubscribed debug test harness.

Run platform-specific shell and PTY changes on both Linux and macOS when
available. To reproduce the macOS CI shape, run the full test suite serially.

Detached foreground CLI fixtures wait for a bounded nonblocking Unix connection
and check child health before attaching, not merely for a socket pathname. A
pathname may already exist before `listen` or remain after daemon exit. The
readiness probe sends no bytes and performs no control initialization,
authentication, or role selection; the real attach still owns those contracts
and its initial terminal frame. Each attempt and the whole wait are bounded,
including full-backlog cases. Failures distinguish child exit, connect errors,
and timeout with child status/error codes only, never child output. Owned process
guards kill and reap unfinished children on failure. Deterministic regressions
cover bind-before-listen, stale sockets, child exit, and protocol-inert probes;
successful reruns do not establish a historical startup failure's cause.

The foreground serving pane-status rails/zen fixture requires its startup
acknowledgement before terminal presentation and a current default-shell label
in the reconstructed top pane row plus current default bottom-window actions.
It replays accumulated PTY bytes through `TerminalScreen`: production SGR boundaries and title-only
differential repaints need not contain a contiguous raw label. Body echoes,
erased/stale labels, or a late/missing serving marker cannot pass. Deterministic
tests use the production full-frame and differential encoders and arbitrary
reader chunk boundaries. This is a fixture-only predicate correction; startup
timeouts, command controls, and subsequent diagnostic rails/zen assertions are
unchanged. The historical intermittent timeout's cause remains unestablished.

The managed-shell recipe invokes
`scripts/test-managed-shell-reliability.sh`. The wrapper builds each library
test binary once with a separate
900-second budget, then runs its harness with a 300-second budget per suite
(600 seconds for the macOS large semantic-patch case). It prints phase names
and budgets so compilation timeouts cannot be mistaken for hung tests. Override
these limits with `MANAGED_SHELL_BUILD_TIMEOUT`, `MANAGED_SHELL_SUITE_TIMEOUT`,
and `MANAGED_SHELL_LONG_SUITE_TIMEOUT`. Run `timeout 120s sh
scripts/test-managed-shell-reliability-test.sh` for wrapper regression coverage;
the real supported shells must be installed for this check too. CI bounds the
workspace test step to 25 minutes, the Linux managed-shell step to 45 minutes,
and release-load compilation plus execution to 30 minutes.

## Change discipline

Keep a change in its subsystem owner, add focused happy-path and relevant
failure or edge coverage, and update user documentation or configuration
examples when behavior changes. Do not add compatibility shims unless the task
requires them; preserve explicit persistence/protocol contracts and required
configuration/data migrations. Treat `SPEC.md` as the normative contract and
update it when a behavioral contract changes. Document public contracts and
non-obvious or safety-sensitive private behavior with specific explanations,
not mandatory long-form boilerplate for every item or test.

Before handoff, review the diff and report commands actually run, their
outcomes, and any skipped validation. Follow the task-owned checkpoint and
completion commit rules in `AGENTS.md`; read-only work and local research notes
need no commit. Task-specific research/plans may go in `docs/reference/` when
useful, but never stage or commit that directory. Durable memory is only for
stable reusable knowledge allowed by its active contract, not task state.

## Related pages

- [Workspace architecture](architecture.md)
- [AGENTS.md](../../AGENTS.md)
- [SPEC.md](../../SPEC.md)

## Next step

Return to [the manual](../README.md) for product documentation, or follow
[AGENTS.md](../../AGENTS.md) to implement and hand off a repository change.
