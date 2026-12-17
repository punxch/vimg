"""Acceptance logic for the resident timing harness; no video or Windows API needed."""

import importlib.util
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('bench_service', Path(__file__).with_name('bench-service.py'))
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


def run(arm, renders, peak_mb=450):
    return dict(round=0, arm=arm, jobs=[
        dict(render=value, memory=None if peak_mb is None else
             dict(peak_ws_mib=peak_mb * 1000000 / 1048576)) for value in renders])


class EnvironmentTests(unittest.TestCase):
    def test_child_keeps_cache_and_default_preroll_threshold_despite_parent_overrides(self):
        parent = dict(PATH='tools', GRIDTHUMB_DEBUG='1', GT_PROTO_PROBE='1',
                      GT_BENCH_DT3_THRESHOLD='0', GT_SUBPROCESS_ENCODER='1',
                      GT_BENCH_VIDEO='other.mkv', GT_BENCH_REPETITIONS='99')
        with tempfile.TemporaryDirectory() as work, mock.patch.dict(os.environ, parent, clear=True):
            args = SimpleNamespace(output_dir=Path(work), repo=Path(work), test_exe='test.exe',
                                   video='sample.mkv', jobs_per_process=4, dll_dir='dlls')
            # Inspect the actual launch boundary without requiring Windows counters or a video.
            with mock.patch.object(bench.subprocess, 'Popen', side_effect=OSError('stop')) as launch:
                with self.assertRaisesRegex(OSError, 'stop'):
                    bench.measure(args, 0, 'fresh', None)
            self.assertEqual(launch.call_args.kwargs['env'], dict(
                PATH='dlls' + os.pathsep + 'tools', GT_BENCH_PACED='1', GT_BENCH_PROFILE='1',
                GT_BENCH_VIDEO='sample.mkv', GT_BENCH_REPETITIONS='4'))
            self.assertEqual(dict(os.environ), parent)


class AcceptanceTests(unittest.TestCase):
    def test_load_groups_describe_samples_without_relaxing_absolute_budget(self):
        runs = [run(arm, [1.0] + [1.1] * 24 + [1.6] * 25) for arm in ['fresh', 'aged']]
        for result in runs:
            for job in result['jobs']:
                job.update(other_pct=20 if job['render'] < 1.3 else 50, cpu=10,
                           phases={'first_grid': job['render'] - .2, 'encoder_tail': .2})
        result = bench.summarize(runs, 2, max_p95_seconds=1.3)
        bins = result['cpu_load']['fresh']['bins']
        self.assertEqual([group['samples'] for group in bins], [24, 0, 25])
        self.assertEqual(bins[0]['render']['p95'], 1.1)
        self.assertEqual(bins[2]['render']['p95'], 1.6)
        self.assertTrue(result['budget_exceeded'])

    def test_missing_or_invalid_load_observations_remain_explicit(self):
        runs = [run(arm, [1.2] * 10) for arm in ['fresh', 'aged']]
        for result in runs:
            for job, invalid in zip(result['jobs'][1:], [float('nan'), float('inf'), -1, 101]):
                job['other_pct'] = invalid
        result = bench.summarize(runs, 1.3)
        self.assertEqual(result['cpu_load']['fresh']['unclassified_samples'], 9)
        self.assertTrue(all(group['samples'] == 0 for group in result['cpu_load']['fresh']['bins']))

    def test_stable_slow_run_passes_age_gate_but_fails_latency_budget(self):
        runs = [run(arm, [1.4] * 50) for arm in ['fresh', 'aged']]
        result = bench.summarize(runs, 1.3, max_p95_seconds=1.3)
        self.assertFalse(result['slowdown_detected'])
        self.assertTrue(result['budget_exceeded'])
        self.assertEqual([v['metric'] for v in result['budget_violations']],
                         ['warm_p95_seconds', 'warm_p95_seconds'])

    def test_fast_process_cannot_hide_another_process_tail(self):
        runs = [run('fresh', [1.0] * 50), run('aged', [1.0] * 47 + [1.4] * 3)]
        result = bench.summarize(runs, 2, max_p95_seconds=1.3)
        self.assertEqual(len(result['budget_violations']), 1)
        self.assertEqual(result['budget_violations'][0]['arm'], 'aged')

    def test_first_render_is_excluded_from_warm_budget(self):
        runs = [run(arm, [2.0] + [1.2] * 49) for arm in ['fresh', 'aged']]
        result = bench.summarize(runs, 1.3, max_p95_seconds=1.3)
        self.assertFalse(result['budget_exceeded'])
        self.assertEqual(result['process_budgets'][0]['warm_samples'], 49)

    def test_memory_budget_uses_decimal_mb_and_includes_first_render(self):
        runs = [run(arm, [1.2] * 10, peak_mb=512) for arm in ['fresh', 'aged']]
        self.assertFalse(bench.summarize(runs, 1.3, max_peak_mb=512)['budget_exceeded'])
        runs[0]['jobs'][0]['memory']['peak_ws_mib'] = 490
        result = bench.summarize(runs, 1.3, max_peak_mb=512)
        self.assertEqual(result['budget_violations'][0]['metric'], 'peak_ws_mb')
        self.assertGreater(result['budget_violations'][0]['observed'], 512)

    def test_unavailable_memory_fails_required_memory_budget(self):
        runs = [run(arm, [1.2] * 10, peak_mb=None) for arm in ['fresh', 'aged']]
        self.assertTrue(bench.summarize(runs, 1.3, max_peak_mb=512)['budget_exceeded'])

    def test_omitting_budgets_preserves_age_only_acceptance(self):
        runs = [run(arm, [1.4] * 10, peak_mb=None) for arm in ['fresh', 'aged']]
        result = bench.summarize(runs, 1.3)
        self.assertFalse(result['budget_exceeded'])
        self.assertFalse(result['slowdown_detected'])


if __name__ == '__main__':
    unittest.main()
