import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import holistic


class WarmAcceptanceTests(unittest.TestCase):
    def warm_checkout(self, root, stack='remote'):
        checkout = root / 'warm-heavy' / f'{stack}-test'
        checkout.mkdir(parents=True)
        (checkout / 'Cargo.toml').write_text('')
        path = checkout / holistic.REPOS['jcode']['edit_file']
        path.parent.mkdir(parents=True)
        original = holistic.REPOS['jcode']['edit_anchor'] + '    vec![]\n}\n'
        path.write_text(original)
        return path, original

    def test_failed_warmup_never_starts_measurement_and_restores(self):
        failures = [(1, [], 1), (0, ['missing summary'], 1), (0, [], 0),
                    (0, [], 1)]  # Last case has no compiler marker.
        for exit_code, errors, passed in failures:
            with self.subTest(exit=exit_code, errors=errors, passed=passed):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    path, original = self.warm_checkout(root)
                    warmup = {'stack': 'stock', 'exit': exit_code,
                              'errors': list(errors), 'passed': passed, '_out': ''}
                    with patch.object(holistic, 'ROOT', root), \
                         patch.object(holistic, 'run_cmd', return_value=warmup) as run:
                        with self.assertRaisesRegex(RuntimeError, 'warmup failed'):
                            holistic.run_warm('warm-heavy', [('test', 'jcode', 'test', [], True)], ['remote'], 3)
                        self.assertEqual(run.call_count, 1)
                        self.assertEqual(path.read_text(), original)

    def test_prime_exception_restores_backup(self):
        for failure_point in ('run_cmd', 'verify_marker'):
            with self.subTest(failure_point=failure_point), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                path, original = self.warm_checkout(root)
                with patch.object(holistic, 'ROOT', root), \
                     patch.object(holistic, 'run_cmd', return_value={}), \
                     patch.object(holistic, failure_point, side_effect=RuntimeError('prime error')):
                    with self.assertRaisesRegex(RuntimeError, 'prime error'):
                        holistic.run_warm('warm-heavy', [('test', 'jcode', 'test', [], True)], ['remote'], 1)
                self.assertEqual(path.read_text(), original)

    def test_both_stacks_prime_unique_dirty_edits_before_measurements(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            backups = dict(self.warm_checkout(root, st) for st in ('stock', 'remote'))
            events = []
            markers = []

            def run(stack, checkout, sub, args):
                text = (checkout / holistic.REPOS['jcode']['edit_file']).read_text()
                marker = text.split('let ')[1].split(' =')[0]
                self.assertEqual(text.count('let holistic_w_'), 1)
                markers.append(marker)
                events.append(stack)
                return dict(stack=stack, exit=0, errors=[], passed=3,
                            _out=marker, wall=1)

            with patch.object(holistic, 'ROOT', root), \
                 patch.object(holistic, 'run_cmd', side_effect=run):
                samples = holistic.run_warm('warm-heavy', [('test', 'jcode', 'test', [], True)],
                                             ['stock', 'remote'], 1)
            self.assertEqual(events, ['stock', 'remote', 'stock', 'remote'])
            self.assertEqual(len(set(markers)), 4)
            self.assertEqual(len(samples), 2)
            self.assertTrue(all(s['measurement'] == 'resident-steady-state' for s in samples))
            for path, original in backups.items():
                self.assertEqual(path.read_text(), original)

    def test_interrupted_markers_are_removed_without_other_source_edits(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / holistic.REPOS['jcode']['edit_file']
            path.parent.mkdir(parents=True)
            clean = 'fn test() {\n    let user_variable = 0usize;\n}\n'
            path.write_text(clean.replace('fn test() {\n', 'fn test() {\n    let holistic_w_deadbeef = 0usize;\n'))
            holistic.clear_interrupted_markers(root, 'jcode')
            self.assertEqual(path.read_text(), clean)
            before = path.stat().st_mtime_ns
            holistic.clear_interrupted_markers(root, 'jcode')
            self.assertEqual(path.stat().st_mtime_ns, before)

    def test_hosted_sample_preserves_reported_toolchain_identity(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            summary = root / '.justrust' / 'runs' / 'test-run' / 'summary.json'
            summary.parent.mkdir(parents=True)
            summary.write_text(json.dumps({
                'remote': {'machine': 'hosted'}, 'wall': 0.2,
                'toolchain': 'jr-tested-revision', 'client_version': '0.1.86',
            }))
            output = subprocess.CompletedProcess([], 0, 'justrust show test-run', '')
            with patch.object(Path, 'home', return_value=root), \
                 patch.object(holistic, 'power_state', return_value={}), \
                 patch.object(holistic.sp, 'run', return_value=output):
                sample = holistic.run_cmd('remote', root, 'check', [])
            self.assertEqual(sample['toolchain'], 'jr-tested-revision')
            self.assertEqual(sample['client_version'], '0.1.86')
            self.assertEqual(sample['errors'], [])

    def test_saved_result_is_uploaded_to_private_records(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = Path(tmp) / 'result.json'
            with patch('sys.argv', ['holistic', '--only', 'warm-heavy', '--result', str(result)]), \
                 patch.object(holistic, 'ROOT', Path(tmp)), \
                 patch.object(holistic, 'power_state', return_value={'ac': True, 'epp': 'performance'}), \
                 patch.object(holistic.sp, 'check_output', return_value='test-version'), \
                 patch.object(holistic, 'run_warm', return_value=[]), \
                 patch.object(holistic, 'upload_result') as upload, \
                 patch('builtins.print'):
                holistic.main()
            self.assertTrue(result.exists())
            upload.assert_called_once_with(result)

    def test_nonzero_exit_is_excluded_even_without_errors(self):
        sample = {'scenario': 'test', 'category': 'warm-heavy', 'stack': 'remote',
                  'wall': 0.1, 'exit': 1, 'errors': []}
        self.assertEqual(holistic.summarize([sample])['rows'], {})

    def pair(self, category='warm-heavy'):
        return [dict(scenario='test', category=category, stack=stack, round=0,
                     wall=wall, exit=0, errors=[], passed=3,
                     power={'ac': True, 'epp': 'performance'},
                     power_after={'ac': True, 'epp': 'performance'})
                for stack, wall in [('stock', 2), ('remote', 1)]]

    def test_valid_pair_is_accepted(self):
        summary = holistic.summarize(self.pair())
        self.assertEqual(summary['rows']['test']['speedup'], 2)
        self.assertEqual(summary['rejected_samples'], [])

    def test_warm_test_count_mismatch_rejects_both_sides(self):
        for category in ('warm-heavy', 'warm-tiny', 'agent-paced'):
            with self.subTest(category=category):
                samples = self.pair(category)
                samples[1]['passed'] = 4
                summary = holistic.summarize(samples)
                self.assertEqual(summary['rows'], {})
                self.assertEqual(len(summary['rejected_samples']), 2)

    def test_pair_requires_power_before_and_after_for_both_stacks(self):
        for category in ('warm-heavy', 'cold-clone', 'worktree', 'swarm-4'):
            for side in (0, 1):
                for field in ('power', 'power_after'):
                    for state in (None, {}, {'ac': False, 'epp': 'performance'},
                                  {'ac': True, 'epp': 'balance_power'}):
                        with self.subTest(category=category, side=side, field=field, state=state):
                            samples = self.pair(category)
                            samples[side][field] = state
                            self.assertEqual(holistic.summarize(samples)['rows'], {})

    def test_missing_test_counts_fail_closed_but_check_zero_is_valid(self):
        samples = self.pair()
        for sample in samples:
            del sample['passed']
        self.assertEqual(holistic.summarize(samples)['rows'], {})
        for sample in samples:
            sample['passed'] = 0
        self.assertEqual(holistic.summarize(samples)['rows']['test']['speedup'], 2)

    def test_hosted_only_battery_diagnostic_is_allowed(self):
        sample = self.pair()[1]
        sample['power'] = sample['power_after'] = {'ac': False, 'epp': 'power'}
        summary = holistic.summarize([sample])
        self.assertEqual(summary['rows']['test']['hosted_median_s'], 1)
        self.assertIsNone(summary['rows']['test']['speedup'])

    def test_failed_or_unmatched_pair_cannot_bias_medians(self):
        for change in ({'round': 1}, {'exit': 1}, {'errors': ['bad marker']}):
            with self.subTest(change=change):
                samples = self.pair()
                samples[1].update(change)
                self.assertEqual(holistic.summarize(samples)['rows'], {})

    def test_invalid_pair_does_not_discard_other_valid_round(self):
        samples = self.pair() + self.pair()
        for sample in samples[2:]:
            sample['round'] = 1
        samples[0]['passed'] = 10
        summary = holistic.summarize(samples)
        self.assertEqual(summary['rows']['test']['n_stock'], 1)
        self.assertEqual(summary['rows']['test']['n_hosted'], 1)

    def test_swarm_agent_power_transition_rejects_pair(self):
        samples = self.pair('swarm-4')
        samples[1]['agents'] = [{'power': {'ac': True, 'epp': 'performance'},
                                 'power_after': {'ac': False, 'epp': 'performance'}}]
        self.assertEqual(holistic.summarize(samples)['rows'], {})

    def test_command_records_power_immediately_after_execution(self):
        before = {'ac': True, 'epp': 'performance'}
        after = {'ac': False, 'epp': 'power'}
        events = []

        def power():
            events.append('power')
            return before if len(events) == 1 else after

        def run(*args, **kwargs):
            events.append('run')
            return subprocess.CompletedProcess([], 0, '', '')

        with patch.object(holistic, 'power_state', side_effect=power), \
             patch.object(holistic.sp, 'run', side_effect=run):
            sample = holistic.run_cmd('stock', Path('.'), 'check', [])
        self.assertEqual(events, ['power', 'run', 'power'])
        self.assertEqual(sample['power'], before)
        self.assertEqual(sample['power_after'], after)


if __name__ == '__main__':
    unittest.main()
