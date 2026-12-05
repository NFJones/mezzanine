"""Test the workspace runner's result and process boundaries without rebuilding Rust."""

import json
import os
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock


runner = runpy.run_path(str(Path(__file__).with_name('run-workspace-tests.py')))
error = runner['RunError']


def row(kind, state, **fields):
    return dict(type=kind, event=state, **fields)


def discovered(cases):
    return [row('suite', 'discovery'),
            *(row('test', 'discovered', name=n, ignore=i) for n, i in cases.items()),
            row('suite', 'completed', tests=len(cases), benchmarks=0,
                total=len(cases), ignored=sum(cases.values()))]


def completed(cases, filtered=0):
    rows = [row('suite', 'started', test_count=len(cases))]
    for name, ignored in cases.items():
        rows.append(row('test', 'started', name=name))
        rows.append(row('test', 'ignored' if ignored else 'ok', name=name, exec_time=0))
    rows.append(row('suite', 'ok', passed=len(cases) - sum(cases.values()),
                    ignored=sum(cases.values()), failed=0, measured=0, filtered_out=filtered))
    return rows


class WorkspaceRunnerTests(unittest.TestCase):
    def test_discovery_and_terminals_require_exact_inventory(self):
        cases = {'one': False, 'two': True}
        inventory = discovered(cases)
        self.assertEqual(runner['discovery'](inventory), cases)
        with self.assertRaises(error):
            runner['discovery'](inventory[:2] + inventory[1:])
        good = completed(cases, filtered=7)
        warning = row('test', 'timeout', name='one')
        check = runner['outcomes']
        self.assertEqual(check(good[:2] + [warning] + good[2:], cases, 7), {'one': 0})
        for invalid in (good[:2] + [warning] + good[3:], good[:3] + good[2:],
                        good[:1] + [good[2], good[1]] + good[3:],
                        good[:2] + [row('test', 'failed', name='one')] + good[3:],
                        good[:2] + [row('test', 'ok', name='extra')] + good[3:]):
            with self.assertRaises(error):
                check(invalid, cases, 7)
        with self.assertRaises(error):
            check(good, cases, 0)

    def test_live_process_rejects_text_nonzero_exit_and_timeout(self):
        run = runner['run_harness']
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'events.jsonl'
            launch = (sys.executable, directory, {})
            code = 'print(' + repr(json.dumps(row('suite', 'started'))) + ', flush=True)'
            with mock.patch.dict(run.__globals__, JSON_FLAGS=[]):
                def invoke(source, seconds=5):
                    return run(launch, ['-c', source], path, time.monotonic() + seconds)

                self.assertEqual(invoke(code), [row('suite', 'started')])
                for bad in ('print("noise", flush=True); ' + code,
                            code + '; print(".{invalid}", flush=True)',
                            'print(\'{}\', end="", flush=True)'):
                    with self.assertRaisesRegex(error, 'invalid libtest event'):
                        invoke(bad)
                with self.assertRaisesRegex(error, 'libtest exited 9'):
                    invoke(code + '; raise SystemExit(9)')
                with self.assertRaisesRegex(error, 'timed out'):
                    invoke(code + '; import time; time.sleep(60)', seconds=0.2)

    def test_failed_product_batch_does_not_cancel_unrelated_batches(self):
        suite = runner['suite']
        cases = {f'case_{n:02}': False for n in range(32)}
        serial = next(iter(runner['SERIAL_PRODUCT_CASES']))
        cases[serial] = False
        started = []

        def harness(launch, flags, path, deadline):
            found = cases if launch == 'product' else {'integration': False}
            if flags == ['--list']:
                return discovered(found)
            names = flags[flags.index('--exact') + 1:] if '--exact' in flags else list(found)
            if serial in names:
                self.assertEqual(names, [serial])
                self.assertIn('--test-threads=1', flags)
                self.assertCountEqual(started, [*(cases.keys() - {serial}), 'integration'])
            started.extend(names)
            if 'case_00' in names:
                raise error('simulated harness failure')
            return completed({n: found[n] for n in names}, len(found) - len(names))

        launches = [(('product', ('lib',), 'mezzanine'), 'product'),
                    (('product', ('test',), 'other'), 'integration')]
        with mock.patch.object(sys, 'platform', 'linux'), \
             mock.patch('os.process_cpu_count', return_value=28, create=True), \
             mock.patch.dict(suite.__globals__, run_harness=harness):
            with self.assertRaisesRegex(error, 'simulated harness failure'):
                suite(launches, Path('.'), time.monotonic() + 5)
        self.assertCountEqual(started, [*cases, 'integration'])

    def run_wrapper_with_child(self, mode, detached, phase='test', inherit_stdout=False):
        script = str(Path(__file__).with_name('run-workspace-tests.py').resolve())
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            marker = root / 'pids'
            # The inner process has a finite lifetime even against a broken
            # runner. In the build-pipe case it inherits Cargo's private pipe,
            # never the outer test's capture pipes.
            workload = """
import os, pathlib, subprocess, sys, time
marker = pathlib.Path(sys.argv[1])
detached = sys.argv[2] == 'True'
child_code = ('import pathlib, signal, sys, time; '
              'ready = pathlib.Path(sys.argv[1]); '
              'signal.signal(signal.SIGTERM, signal.SIG_IGN); '
              'ready.touch(); time.sleep(12)' if detached and sys.argv[3] == 'cancel'
              else 'import time; time.sleep(12)')
child_ready = marker.with_suffix('.child-ready')
if sys.argv[3] == 'exited_child':
    child_pid = os.fork()
    if child_pid == 0:
        os._exit(0)
    # Leave an already-exited child for the subreaper, not a live group leak.
    os.waitid(os.P_PID, child_pid, os.WEXITED | os.WNOWAIT)
elif sys.argv[3] == 'exited_descendant':
    intermediate = os.fork()
    if intermediate == 0:
        os.setpgid(0, 0)
        child_pid = os.fork()
        if child_pid == 0:
            os._exit(0)
        os.waitid(os.P_PID, child_pid, os.WEXITED | os.WNOWAIT)
        marker.write_text(f'{os.getppid()} {child_pid}')
        os._exit(0)
    assert os.waitpid(intermediate, 0)[1] == 0
    child_pid = int(marker.read_text().split()[1])
    deadline = time.monotonic() + 2
    while pathlib.Path(f'/proc/{child_pid}').exists():
        assert time.monotonic() < deadline, 'exited descendant still has a PID'
        time.sleep(0.01)
else:
    child_pid = subprocess.Popen([sys.executable, '-c', child_code, str(child_ready)],
                         stdin=subprocess.DEVNULL,
                         stdout=None if sys.argv[4] == 'True' else subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL, start_new_session=detached).pid
if detached and sys.argv[3] == 'cancel':
    deadline = time.monotonic() + 3
    while not child_ready.exists() and time.monotonic() < deadline:
        time.sleep(0.01)
    assert child_ready.exists(), 'detached child did not arm its signal handler'
marker.with_suffix('.new').write_text(f'{os.getpid()} {child_pid}')
marker.with_suffix('.new').replace(marker)
if sys.argv[3] == 'cancel':
    time.sleep(12)
elif sys.argv[3] == 'failure':
    sys.exit(9)
"""
            driver = """
import pathlib, runpy, subprocess, sys
script, root, workload, detached, mode, phase, inherit_stdout = sys.argv[1:]
runner = runpy.run_path(script)
main = runner['main']
state = main.__globals__
state['ROOT'] = pathlib.Path(root)
state['JSON_FLAGS'] = []
args = ['-c', workload, str(pathlib.Path(root) / 'pids'), detached, mode, inherit_stdout]
def suite(launches, out, deadline):
    state['run_harness']((sys.executable, root, {}), args,
                         out / 'fixture.jsonl', deadline)
    return (1, 0, 0)
if phase == 'build':
    popen = subprocess.Popen
    def build(cmd, **kwargs):
        assert cmd[0] == 'cargo', 'expected the real build launch path'
        return popen([sys.executable, *args], **kwargs)
    subprocess.Popen = build
else:
    state.update(cargo_launches=lambda deadline: [], suite=suite)
sys.argv = [script]
sys.exit(main())
"""
            with subprocess.Popen([sys.executable, '-B', '-c', driver, script,
                                   directory, workload, str(detached), mode, phase, str(inherit_stdout)],
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                  text=True) as wrapper:
                try:
                    if mode == 'cancel':
                        deadline = time.monotonic() + 4
                        while not marker.is_file() and wrapper.poll() is None and time.monotonic() < deadline:
                            time.sleep(0.025)
                        self.assertTrue(marker.is_file(), 'workload did not publish its readiness')
                        wrapper.send_signal(signal.SIGTERM)
                    _, stderr = wrapper.communicate(timeout=10)
                finally:
                    if wrapper.poll() is None:
                        wrapper.terminate()
                        wrapper.wait(timeout=8)
                self.assertEqual(wrapper.returncode,
                                 {'success': 0, 'exited_child': 0, 'exited_descendant': 0,
                                  'failure': 1, 'cancel': 143}[mode], stderr)
            pids = list(map(int, marker.read_text().split()))
            if sys.platform == 'linux':
                for pid in pids:
                    self.assertFalse(Path(f'/proc/{pid}').exists(), f'owned PID {pid} was not reaped\n{stderr}')
            self.assertIn('build: building the locked workspace', stderr)
            self.assertIn('cleanup: checking for remaining owned processes', stderr)
            if mode in ('success', 'exited_child', 'exited_descendant'):
                self.assertIn('complete: 1 harnesses: 0 passed, 0 ignored', stderr)
                self.assertEqual(list((root / 'target').iterdir()), [])
            else:
                self.assertIn('Test receipts retained in', stderr)
                expected = 'Cargo launch discovery exited 9' if phase == 'build' else 'libtest exited 9'
                self.assertIn('interrupted by SIGTERM' if mode == 'cancel' else expected, stderr)

    def test_cancellation_reaps_direct_child_and_its_group(self):
        self.run_wrapper_with_child('cancel', detached=False)

    def test_build_cancellation_reaps_cargo_group(self):
        self.run_wrapper_with_child('cancel', detached=False, phase='build')

    @unittest.skipUnless(sys.platform == 'linux', 'Linux subreaper custody')
    def test_exited_group_child_is_reaped_without_failing_the_run(self):
        self.run_wrapper_with_child('exited_child', detached=False)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux subreaper custody')
    def test_exited_descendant_is_reaped_while_harness_waits_for_it(self):
        self.run_wrapper_with_child('exited_descendant', detached=False)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux subreaper custody')
    def test_detached_writer_cannot_hold_cargo_cleanup_open(self):
        self.run_wrapper_with_child('failure', detached=True, phase='build', inherit_stdout=True)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux subreaper custody')
    def test_linux_reaps_detached_children_on_success_failure_and_cancellation(self):
        for mode in ('success', 'failure', 'cancel'):
            with self.subTest(mode=mode):
                self.run_wrapper_with_child(mode, detached=True)


if __name__ == '__main__':
    unittest.main()
