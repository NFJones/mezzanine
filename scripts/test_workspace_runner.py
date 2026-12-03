"""Test the workspace runner's result and process boundaries without rebuilding Rust."""

import json
from pathlib import Path
import runpy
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


if __name__ == '__main__':
    unittest.main()
