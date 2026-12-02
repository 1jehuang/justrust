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
                         patch.object(holistic, 'inject_marker') as inject:
                        with self.assertRaisesRegex(RuntimeError, 'warmup failed'):
                            holistic.run_warm('warm-heavy', [('test', 'jcode', 'test', [], True)], ['remote'], 3)
                        self.assertEqual(run.call_count, 1)
                        inject.assert_not_called()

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
