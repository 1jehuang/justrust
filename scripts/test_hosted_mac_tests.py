"""Offline checks for the returned hosted Mac test harnesses. No binary is executed."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import struct
from subprocess import CompletedProcess
import tempfile
import unittest
from unittest.mock import call, patch


def load(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


HERE = Path(__file__).resolve().parent
probe = load(HERE / 'verify-hosted-mac.py')
checks = load(HERE.parent / 'ci/hosted_mac_tests.py')
RUN = '20261210-123456789-1234'
OK = CompletedProcess([], 0, '')


def passed(test):
    return CompletedProcess([], 0, f'\nrunning 1 test\ntest {test} ... ok\n\n'
                            'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n')


class HostedMacTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.home, self.dest = self.root / 'jr', self.root / 'run'
        self.env = {'PATH': '/usr/bin:/bin', 'HOME': str(self.dest)}
        self.manifest = self.home / 'runs' / RUN / 'selected-artifacts.json'
        self.manifest.parent.mkdir(parents=True)
        self.debug = self.root / 'target' / probe.TARGET / 'debug'
        self.smoke = self.debug / 'build/darwin-smoke/0123456789abcdef/out/darwin_smoke-0123456789abcdef'
        self.tool = self.debug / 'deps/release_tool-fedcba9876543210'
        self.artifacts = []
        for name, app in [('darwin-smoke', self.smoke), ('release-tool', self.tool)]:
            app.parent.mkdir(parents=True)
            app.write_bytes(struct.pack('<10I', 0xfeedfacf, 0x0100000c, 0, 2, 1, 8, 0, 0, 0, 8) + name.encode())
            app.chmod(0o700)
            self.artifacts.append(dict(reason='compiler-artifact', package_id=f'path+file:///worker#{name}@0.1.0',
                                       target=dict(name=name, kind=['bin'], crate_types=['bin'], test=True),
                                       profile=dict(test=True), executable=str(app), filenames=[str(app)]))
        self.manifest.write_text(json.dumps(self.artifacts))
        self.output = (f'justrust test executable: {self.tool}\njustrust test executable: {self.smoke}\n'
                       f'justrust remote: transfer details; selected manifest {self.manifest}\n')
        invoke = patch.object(probe, 'invoke')
        self.invoke = invoke.start()
        self.addCleanup(invoke.stop)

    def collect(self, output=None, run=RUN):
        checks.collect(probe, self.root, self.home, run, CompletedProcess([], 0, output or self.output))

    def execute(self):
        with patch.dict(os.environ, {}, clear=True), contextlib.redirect_stdout(io.StringIO()):
            checks.execute(probe, self.root, self.home, self.dest, self.env)

    def test_both_layouts_verified_then_both_named_tests_run_without_credentials(self):
        self.collect()
        self.invoke.assert_not_called()
        self.invoke.side_effect = [OK, passed('darwin_c_archive'), OK, passed('release_arch')]
        self.execute()
        expected = []
        for app, test in [(self.smoke, 'darwin_c_archive'), (self.tool, 'release_arch')]:
            expected.append(call(self.dest, ['codesign', '--verify', '--strict', app], self.env))
            expected.append(call(self.dest, [app, '--exact', test, '--color', 'never'], self.env))
        self.assertEqual(self.invoke.call_args_list, expected)

    def test_requires_this_runs_manifest_and_exactly_the_two_reported_paths(self):
        other = '20261210-123456789-5678'
        with self.assertRaises(SystemExit):
            self.collect(run=other)
        for text in (self.output.replace(RUN, other), self.output.replace(str(self.smoke), str(self.tool)),
                     self.output.split('\n', 1)[1], self.output + f'justrust test executable: {self.tool}\n'):
            with self.subTest(text=text), self.assertRaises(SystemExit):
                self.collect(text)

    def test_rejects_missing_duplicate_and_inaccurate_artifact_records(self):
        smoke, tool = self.artifacts
        target = smoke['target']
        for records in ([tool], [tool, tool], [smoke, tool, smoke], [dict(smoke, profile={'test': 1}), tool],
                        [dict(smoke, filenames=[str(self.tool)]), tool], [dict(smoke, package_id='other'), tool],
                        [dict(smoke, target=dict(target, kind=['lib'])), tool],
                        [dict(smoke, target=dict(target, name='other')), tool]):
            self.manifest.write_text(json.dumps(records))
            with self.subTest(records=records), self.assertRaises(SystemExit):
                self.collect()

    def test_even_matching_reports_cannot_select_a_different_target_or_filename(self):
        for app in (self.debug.parent / 'release' / self.tool.name, self.smoke.with_name(self.tool.name),
                    self.tool.with_name('release_tool-notahash')):
            app.parent.mkdir(exist_ok=True)
            self.tool.rename(app)
            self.artifacts[1].update(executable=str(app), filenames=[str(app)])
            self.manifest.write_text(json.dumps(self.artifacts))
            with self.subTest(app=app), self.assertRaises(SystemExit):
                self.collect(self.output.replace(str(self.tool), str(app)))
            app.rename(self.tool)

    def test_rejects_stale_extra_missing_linked_and_non_macho_products(self):
        stale = self.debug / 'old'
        stale.write_bytes(b'old')
        with self.assertRaises(SystemExit):
            self.collect()
        stale.unlink()
        self.tool.unlink()
        with self.assertRaises(SystemExit):
            self.collect()
        self.tool.symlink_to(self.smoke)
        with self.assertRaises(SystemExit):
            self.collect()
        self.tool.unlink()
        self.tool.write_bytes(b'wrong architecture')
        self.tool.chmod(0o700)
        with self.assertRaises(SystemExit):
            self.collect()

    def test_rechecks_both_binaries_and_manifest_before_any_execution(self):
        self.collect()
        for path in (self.tool, self.smoke, self.manifest):
            original = path.read_bytes()
            path.write_bytes(original + b' ')
            with self.subTest(path=path), self.assertRaisesRegex(SystemExit, 'changed'):
                self.execute()
            path.write_bytes(original)
        self.tool.unlink()
        with self.assertRaises(SystemExit):
            self.execute()
        self.invoke.assert_not_called()

    def test_credentials_bad_signatures_and_false_successes_fail_closed(self):
        self.collect()
        with patch.dict(self.env, JCODE_API_KEY='offline'), self.assertRaises(SystemExit):
            self.execute()
        self.invoke.assert_not_called()
        good = passed('darwin_c_archive')
        for responses in ([CompletedProcess([], 1, '')], [OK, OK], [OK, passed('other')],
                          [OK, CompletedProcess([], 1, good.stdout)], [OK, good, OK, good],
                          [OK, CompletedProcess([], 0, good.stdout.replace('0 filtered', '1 filtered'))]):
            self.invoke.side_effect = responses
            with self.subTest(responses=responses), self.assertRaises(SystemExit):
                self.execute()
