import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import holistic


class WarmAcceptanceTests(unittest.TestCase):
    def test_failed_warmup_never_starts_measurement(self):
        for exit_code, errors, passed in [(1, [], 1), (0, ['missing summary'], 1), (0, [], 0)]:
            with self.subTest(exit=exit_code, errors=errors, passed=passed):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    checkout = root / 'warm-heavy' / 'remote-test'
                    checkout.mkdir(parents=True)
                    (checkout / 'Cargo.toml').write_text('')
                    warmup = {'exit': exit_code, 'errors': errors, 'passed': passed}
                    with patch.object(holistic, 'ROOT', root), \
                         patch.object(holistic, 'run_cmd', return_value=warmup) as run, \
                         patch.object(holistic, 'clear_interrupted_markers'), \
                         patch.object(holistic, 'inject_marker') as inject:
                        with self.assertRaisesRegex(RuntimeError, 'warmup failed'):
                            holistic.run_warm('warm-heavy', [('test', 'jcode', 'test', [], True)], ['remote'], 3)
                        self.assertEqual(run.call_count, 1)
                        inject.assert_not_called()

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


if __name__ == '__main__':
    unittest.main()
