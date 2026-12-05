#!/usr/bin/env python3
"""Run the locked workspace suite using Cargo's launch context and bounded libtest batches."""

import concurrent.futures
import ctypes
import json
import math
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time


JSON_FLAGS = ['-Z', 'unstable-options', '--format', 'json']
ROOT = Path(__file__).resolve().parent.parent
MAX_LOG_BYTES = 16 * 1024 * 1024
MAX_CARGO_BYTES = 64 * 1024 * 1024
STARTED = time.monotonic()
STOP_SIGNAL = None
# These fixtures failed during parallel qualification. They retain their
# original deadlines and assertions, but do not overlap other harnesses.
SERIAL_PRODUCT_CASES = frozenset({
    'runtime::tests::agent::shell::state::runtime_missing_environment_defers_bubblewrap_action_for_pending_bootstrap',
    'runtime::processes::spawned_shell::tests::spawned_executor_completion_does_not_wait_for_escaped_descendant_pipes',
})


class RunError(Exception):
    pass


def require(ok, message):
    if not ok:
        raise RunError(message)


def log(stage, message):
    try:
        print(f'[workspace-tests +{time.monotonic() - STARTED:.1f}s] {stage}: {message}',
              file=sys.stderr, flush=True)
    except OSError:
        # A disconnected log consumer must not prevent process retirement.
        pass


def request_stop(signum, _frame):
    # A Python signal can interrupt the main thread inside a lock or print.
    # Don't take a lock or perform I/O here.
    global STOP_SIGNAL
    if STOP_SIGNAL is None:
        STOP_SIGNAL = signum


def running(deadline):
    return STOP_SIGNAL is None and time.monotonic() < deadline


def unique_object(pairs):
    row = dict(pairs)
    require(len(row) == len(pairs), 'duplicate JSON key')
    return row


def decode(line):
    def reject_constant(_):
        raise RunError('non-finite JSON constant')

    row = json.loads(line, object_pairs_hook=unique_object, parse_constant=reject_constant)
    require(isinstance(row, dict), 'JSON record is not an object')
    return row


def records(path):
    with path.open('rb') as source:
        for number, line in enumerate(source, 1):
            try:
                require(line.endswith(b'\n'), 'unterminated event record')
                yield decode(line.decode('utf-8'))
            except (ValueError, RunError) as exc:
                raise RunError(f'{path.name}:{number}: invalid libtest event') from exc


def event(row):
    return row.get('type'), row.get('event')


def count_is(row, key, count):
    return type(row.get(key)) is int and row[key] == count


def discovery(rows):
    require(len(rows) >= 2 and event(rows[0]) == ('suite', 'discovery')
            and event(rows[-1]) == ('suite', 'completed'), 'invalid discovery envelope')
    found = {}
    for row in rows[1:-1]:
        name = row.get('name')
        require(event(row) == ('test', 'discovered') and isinstance(name, str)
                and name and not name.startswith('-') and '\0' not in name
                and name not in found and type(row.get('ignore')) is bool,
                'invalid or duplicate test in discovery')
        found[name] = row['ignore']
    summary = rows[-1]
    require(all(count_is(summary, key, n) for key, n in (
        ('tests', len(found)), ('benchmarks', 0), ('total', len(found)),
        ('ignored', sum(found.values())),
    )), 'discovery totals disagree or contain benchmarks')
    return found


def outcomes(rows, selected, filtered):
    require(len(rows) >= 2 and event(rows[0]) == ('suite', 'started')
            and count_is(rows[0], 'test_count', len(selected))
            and event(rows[-1]) == ('suite', 'ok'), 'invalid or failed suite envelope')
    active = set()
    done = set()
    durations = {}
    for row in rows[1:-1]:
        name = row.get('name')
        kind, state = event(row)
        require(kind == 'test' and isinstance(name, str) and name in selected,
                'unexpected test event')
        if state == 'started':
            require(name not in active and name not in done, 'duplicate test start')
            active.add(name)
        else:
            require(name in active, 'test event without a live start')
            if state == 'timeout':  # libtest's over-60-second warning, not a terminal.
                require(not selected[name], 'timeout warning for ignored test')
                continue
            require(state == ('ignored' if selected[name] else 'ok'), 'wrong test outcome')
            active.remove(name)
            done.add(name)
            if state == 'ok':
                seconds = row.get('exec_time')
                require(type(seconds) in (float, int) and 0 <= seconds < math.inf,
                        'invalid test duration')
                durations[name] = seconds
    require(not active and done == selected.keys(), 'incomplete test results')
    ignored = sum(selected.values())
    require(all(count_is(rows[-1], key, n) for key, n in (
        ('passed', len(selected) - ignored), ('ignored', ignored), ('failed', 0),
        ('measured', 0), ('filtered_out', filtered),
    )), 'suite totals disagree with named results')
    return durations


def group_exists(pid):
    try:
        os.killpg(pid, 0)
    except ProcessLookupError:
        return False
    return True


def become_subreaper():
    """On Linux, keep orphaned test descendants under this runner's ownership."""
    if sys.platform != 'linux':
        return False
    # Fail before starting Cargo if this host cannot provide Linux custody.
    Path('/proc/thread-self/children').read_text()
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    prctl.argtypes = [ctypes.c_int, *([ctypes.c_ulong] * 4)]
    prctl.restype = ctypes.c_int
    if prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        errno = ctypes.get_errno()
        raise OSError(errno, os.strerror(errno))
    return True


def reap_adopted_children():
    """Retire this run's Linux children after all worker threads have joined.

    Each adoption is owned by the kernel. Only this thread reaps now, so a
    listed child cannot lose its PID and be replaced before it is signaled.
    Killing a child can adopt another generation; only ECHILD proves done.
    """
    signaled = set()
    for sig in (signal.SIGTERM, signal.SIGKILL):
        deadline = time.monotonic() + 2
        while True:
            try:
                while True:
                    pid, _ = os.waitpid(-1, os.WNOHANG)
                    if not pid:
                        break
                    signaled.discard(pid)
            except ChildProcessError:
                return
            if time.monotonic() >= deadline:
                break
            for pid in map(int, Path('/proc/thread-self/children').read_text().split()):
                if sig == signal.SIGTERM and pid in signaled:
                    continue
                if pid not in signaled:
                    log('cleanup', f'retiring remaining child PID {pid}')
                try:
                    os.kill(pid, sig)
                    signaled.add(pid)
                except ProcessLookupError:
                    pass
            time.sleep(0.025)
    raise RunError('owned Linux descendants did not retire within the cleanup deadline')


def reap_exited_harness_adoptees(leader_pid):
    """Collect exited Linux adoptees in this harness's session during its run."""
    if sys.platform != 'linux':
        return
    # Linux reparents orphans to the living subreaper's main thread, even
    # when another thread launched the harness. Group waits alone miss
    # descendants in a private hook process group within the same session.
    for pid in map(int, Path('/proc/self/task', str(os.getpid()), 'children').read_text().split()):
        if pid == leader_pid:
            continue  # Popen alone owns this exit status.
        try:
            if os.getsid(pid) == leader_pid:
                os.waitpid(pid, os.WNOHANG)
        except (ProcessLookupError, ChildProcessError):
            # A different session's cleanup can retire a listed process.
            continue


def reap_group_children(pid):
    # Call only after Popen has collected the group leader's exit status.
    try:
        while os.waitpid(-pid, os.WNOHANG)[0]:
            pass
    except ChildProcessError:
        pass


def stop_group(child):
    # Start each command in a private process group. Never signal by name or
    # assume this can reach descendants that created a new session themselves.
    for sig, grace in ((signal.SIGTERM, 2), (signal.SIGKILL, 2)):
        try:
            os.killpg(child.pid, sig)
        except ProcessLookupError:
            break
        end = time.monotonic() + grace
        while time.monotonic() < end:
            if child.poll() is not None:
                reap_group_children(child.pid)
            if not group_exists(child.pid):
                break
            time.sleep(0.05)
        if not group_exists(child.pid):
            break
    child.wait(timeout=2)
    require(not group_exists(child.pid), 'child process group did not retire')


def run_harness(launch, flags, path, deadline):
    exe, cwd, captured = launch
    env = {**captured, 'RUSTC_BOOTSTRAP': '1'}
    env.pop('RUST_TEST_THREADS', None)
    with path.open('wb') as output, path.with_suffix('.err').open('wb') as errors:
        require(running(deadline), 'test run cancelled or timed out')
        child = subprocess.Popen([exe, *JSON_FLAGS, *flags], cwd=cwd, env=env,
                                 stdin=subprocess.DEVNULL, stdout=output, stderr=errors,
                                 start_new_session=True)
        try:
            while True:
                require(all(os.fstat(f.fileno()).st_size <= MAX_LOG_BYTES for f in (output, errors)),
                        f'{path.name}: test output exceeded limit')
                require(running(deadline),
                        f'{path.name}: test run cancelled or timed out')
                reap_exited_harness_adoptees(child.pid)
                rc = child.poll()
                if rc is not None:
                    reap_group_children(child.pid)
                    require(not group_exists(child.pid), f'{path.name}: surviving process group')
                    require(rc == 0, f'{path.name}: libtest exited {rc}')
                    break
                time.sleep(0.025)
        finally:
            if child.returncode is None or group_exists(child.pid):
                stop_group(child)
    return list(records(path))


def cargo_launches(deadline):
    # Cargo invokes this script, not the harness, with its exact cwd and env.
    # Keep that environment in a private pipe and memory, never on disk or in logs.
    capture = json.dumps([sys.executable, str(Path(__file__).resolve()), '--capture'])
    cmd = ['cargo', '--config', 'target."cfg(all())".runner=' + capture,
           'test', '--profile', 'test-opt1', '--workspace', '--all-targets', '--all-features',
           '--no-fail-fast', '--locked', '--quiet', '--message-format=json']
    env = dict(os.environ, TMPDIR=os.path.realpath('/tmp'))
    env.pop('RUSTC_BOOTSTRAP', None)
    env.pop('RUST_TEST_THREADS', None)
    require(running(deadline), 'Cargo cancelled or timed out')
    child = subprocess.Popen(cmd, cwd=ROOT, env=env, stdout=subprocess.PIPE,
                             stdin=subprocess.DEVNULL, start_new_session=True)
    raw = bytearray()
    try:
        fd = child.stdout.fileno()
        os.set_blocking(fd, False)
        while True:
            require(running(deadline), 'Cargo cancelled or timed out')
            rc = child.poll()
            # Drain after observing Cargo exit so its last records are included.
            # A detached descendant can keep the write end open indefinitely.
            for _ in range(64):
                try:
                    chunk = os.read(fd, 65536)
                except BlockingIOError:
                    break
                if not chunk:
                    break
                raw.extend(chunk)
                require(len(raw) <= MAX_CARGO_BYTES, 'Cargo launch output exceeded limit')
            else:
                continue
            if rc is not None:
                reap_group_children(child.pid)
                require(rc == 0, f'Cargo launch discovery exited {rc}')
                require(not group_exists(child.pid), 'surviving Cargo process group')
                break
            time.sleep(0.025)
    finally:
        try:
            if child.returncode is None or group_exists(child.pid):
                stop_group(child)
        finally:
            child.stdout.close()

    builds = {}
    launches = []
    identities = set()
    finished = False
    for line in raw.splitlines():
        try:
            row = decode(line)
        except (ValueError, RunError):
            raise RunError('invalid Cargo or launch-hook JSON') from None
        reason = row.get('reason')
        if reason == 'compiler-artifact' and row.get('executable') and row['profile']['test']:
            target = row['target']
            identity = row['package_id'], tuple(target['kind']), target['name']
            exe = row['executable']
            require(not finished and exe not in builds and identity not in identities,
                    'duplicate or late Cargo test artifact')
            builds[exe] = identity, Path(row['manifest_path']).parent
            identities.add(identity)
        elif reason == 'build-finished':
            require(not finished and row.get('success') is True, 'unsuccessful Cargo build report')
            finished = True
        elif 'workspace_launch' in row:
            exe, cwd, captured = row['workspace_launch']
            require(finished and exe in builds, 'unexpected or duplicate Cargo harness launch')
            identity, package = builds.pop(exe)
            require(Path(cwd).resolve() == package.resolve(), 'wrong Cargo harness working directory')
            launches.append((identity, (exe, cwd, captured)))
        else:
            require(not finished and reason in ('compiler-artifact', 'compiler-message', 'build-script-executed'),
                    'unexpected Cargo output')
    require(finished and launches and not builds, 'incomplete Cargo harness inventory')
    return launches


def schedule(cases, parts):
    """Distribute adjacent names across disjoint batches, with no saved benchmark inputs."""
    names = sorted(cases)
    return [names[i::parts] for i in range(parts) if i < len(names)]


def suite(launches, out, deadline):
    # On Linux use the pilot ceiling of four six-slot product harnesses plus
    # one four-slot lane, scaling down on smaller runners. Preserve serial
    # native execution on macOS, including across harnesses.
    cpu_count = getattr(os, 'process_cpu_count', os.cpu_count)() or 1
    slots = min(28, cpu_count) if sys.platform == 'linux' else 1
    lane = min(4, max(1, slots // 7)) if slots >= 2 else 0
    workers = min(4, max(1, (slots - lane) // 6))
    product_threads = min(6, (slots - lane) // workers)
    log('discovery', f'listing tests in {len(launches)} Cargo harnesses')
    inventory = []
    for index, (identity, launch) in enumerate(launches):
        found = discovery(run_harness(launch, ['--list'], out / f'{index:02}-list.jsonl', deadline))
        inventory.append((identity, launch, found))
    products = [i for i, (identity, _, _) in enumerate(inventory)
                if identity[1:] == (('lib',), 'mezzanine')]
    require(len(products) == 1, 'expected one product library harness')
    product = products[0]
    product_cases = inventory[product][2]
    serial_cases = sorted(SERIAL_PRODUCT_CASES.intersection(product_cases)) if slots > 1 else []
    parallel_cases = product_cases.keys() - set(serial_cases)
    log('discovery', f'{sum(len(found) for _, _, found in inventory)} cases found, '
        f'{sum(sum(found.values()) for _, _, found in inventory)} ignored')

    def execute(i, part, names, threads, filtered):
        identity, launch, found = inventory[i]
        flags = ['--report-time', f'--test-threads={threads}']
        if filtered:
            flags.extend(['--exact', *names])
        path = out / f'{i:02}-{part:02}.jsonl'
        try:
            rows = run_harness(launch, flags, path, deadline)
            times = outcomes(rows, {n: found[n] for n in names}, len(found) - len(names))
        except RunError as exc:
            raise RunError(f'{identity[2]} batch {part}: {exc}') from exc
        log('test', f'{identity[2]} batch {part:02}: {len(times)} passed, '
            f'{len(names) - len(times)} ignored')
        return len(times), len(names) - len(times)

    def execute_product():
        parts = schedule(parallel_cases, 32 if workers > 1 else 1)
        assigned = [name for part in parts for name in part] + serial_cases
        require(len(assigned) == len(product_cases) and set(assigned) == product_cases.keys(),
                'invalid product partition')

        def batch(item):
            if not running(deadline):
                return 'product batch cancelled or timed out'
            try:
                return execute(product, *item, product_threads, len(parts) > 1 or bool(serial_cases))
            except (RunError, OSError, subprocess.TimeoutExpired) as exc:
                return str(exc)

        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            return list(pool.map(batch, enumerate(parts)))

    def one(i, threads):
        return execute(i, 0, list(inventory[i][2]), threads, False)

    results = []
    failures = []

    def collect(fn, *args):
        if running(deadline):
            try:
                results.append(fn(*args))
            except (RunError, OSError, subprocess.TimeoutExpired) as exc:
                failures.append(str(exc))

    def collect_product(batches):
        for result in batches:
            if isinstance(result, str):
                failures.append(result)
            else:
                results.append(result)

    early = [i for i, (identity, _, _) in enumerate(inventory)
             if i > product and identity[1:] == (('test',), 'foreground_cli')]
    log('execution', f'product: {workers} harness slot(s) × {product_threads} test thread(s); '
        f'overlap lane: {lane} test thread(s)')
    if lane:
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(execute_product)
            for i in [*range(product), *early]:
                collect(one, i, lane)
            collect_product(pending.result())
    else:
        for i in range(product):
            collect(one, i, 1)
        collect_product(execute_product())
    remaining = [i for i in range(product + 1, len(inventory)) if not lane or i not in early]
    if remaining and running(deadline):
        log('execution', f'running {len(remaining)} remaining harnesses without overlap')
    for i in remaining:
        collect(one, i, max(1, lane))
    if serial_cases:
        if running(deadline):
            log('execution', f'running {len(serial_cases)} timing-sensitive cases serially')
        collect(execute, product, 32, serial_cases, 1, True)
    require(running(deadline), 'workspace tests cancelled or timed out')
    require(not failures, '\n'.join(failures))
    log('verification', 'checking complete workspace census')
    passed, ignored = map(sum, zip(*results))
    require(passed + ignored == sum(len(found) for _, _, found in inventory), 'incomplete workspace census')
    return len(inventory), passed, ignored


def main():
    if sys.argv[1:2] == ['--capture']:
        require(len(sys.argv) == 4 and sys.argv[3] == '--quiet', 'unsupported Cargo runner arguments')
        print(json.dumps({'workspace_launch': [sys.argv[2], os.getcwd(), dict(os.environ)]}))
        return 0
    require(len(sys.argv) == 1, 'this runner always selects the complete workspace suite')
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, request_stop)
    deadline = time.monotonic() + 1200
    target = ROOT / 'target'
    target.mkdir(exist_ok=True)
    out = Path(tempfile.mkdtemp(prefix='workspace-tests-', dir=target))
    failures = []
    try:
        subreaper = become_subreaper()
        try:
            log('build', 'building the locked workspace and collecting Cargo harness launches')
            result = suite(cargo_launches(deadline), out, deadline)
        finally:
            log('cleanup', 'checking for remaining owned processes')
            if subreaper:
                try:
                    reap_adopted_children()
                except (RunError, OSError) as exc:
                    failures.append(f'cleanup: {exc}')
    except (RunError, OSError, subprocess.TimeoutExpired) as exc:
        failures.insert(0, str(exc))
    if STOP_SIGNAL is not None:
        failures.insert(0, f'interrupted by {signal.Signals(STOP_SIGNAL).name}')
    if failures:
        log('failed', '\n'.join(failures) + f'\nTest receipts retained in {out}')
        return 128 + STOP_SIGNAL if STOP_SIGNAL is not None else 1
    for path in out.iterdir():
        path.unlink()
    out.rmdir()
    harnesses, passed, ignored = result
    log('complete', f'{harnesses} harnesses: {passed} passed, {ignored} ignored')
    return 0


if __name__ == '__main__':
    try:
        sys.exit(main())
    except RunError as error:
        sys.exit(str(error))
