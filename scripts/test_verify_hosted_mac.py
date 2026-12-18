"""Offline tests: no account access or hosted workloads."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location('verify_mac', Path(__file__).with_name('verify-hosted-mac.py'))
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)
RUN = '20261210-123456789-1234'
DIGEST = 'a' * 64


class HostedReleaseTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.out = self.root / 'target'
        self.folder = self.out / probe.TARGET / 'release'
        self.receipt = dict(id=RUN, cwd=str(self.root), exit=0, place='hosted',
                            remote={'machine': 'hosted'}, args=['build', *probe.FLAGS, '-p', 'tool'])

    def test_preview_and_wrong_approval_never_contact_remote(self):
        for extra in ([], ['--approve', 'b' * 64]):
            with self.subTest(extra=extra), patch('sys.argv', ['verify', '--package', 'tool', *extra]), \
                    patch.object(probe.shutil, 'which', return_value='/example/justrust'), \
                    patch.object(probe, 'invoke') as invoke, contextlib.redirect_stdout(io.StringIO()):
                text = f'Cargo.lock\nCargo.toml\n2 tracked files, 10 bytes, SHA-256 {DIGEST}\nNo upload.\n'
                invoke.return_value = subprocess.CompletedProcess([], 0, text)
                if extra:
                    with self.assertRaisesRegex(SystemExit, 'does not match'):
                        probe.main()
                else:
                    probe.main()
                invoke.assert_called_once()
                self.assertEqual(invoke.call_args.args[1][1:], ['support', 'preview'])

    def test_staging_refuses_links_traversal_and_changed_bytes(self):
        (self.root / 'Cargo.toml').write_text('[workspace]\n')
        (self.root / 'link').symlink_to('Cargo.toml')
        for name in ('link', '../outside', '/outside', '.git/config', 'target/result'):
            with self.subTest(name=name), self.assertRaises(SystemExit):
                probe.stage(self.root, self.root / 'copy', [name], DIGEST, 'jr', {})
        with patch.object(probe, 'preview', return_value=(['Cargo.toml'], 'b' * 64)), \
                patch.object(probe, 'invoke', return_value=subprocess.CompletedProcess([], 0)), \
                self.assertRaisesRegex(SystemExit, 'Snapshot changed'):
            (self.root / 'copy/.git').mkdir(parents=True)
            probe.stage(self.root, self.root / 'copy', ['Cargo.toml'], DIGEST, 'jr', {})

    def simulate(self, cpu=0x0100000c, redirected=False):
        def invoke(root, command, env):
            if command[1] == 'build':
                self.assertEqual(command[2:5], ['--remote', '--host-platform', 'linux'])
                self.folder.mkdir(parents=True)
                image = self.folder / 'private-name'
                image.write_bytes(struct.pack('<10I', 0xfeedfacf, cpu, 0, 2, 1, 8, 0, 0, 0, 8))
                image.chmod(0o700)
                return subprocess.CompletedProcess([], 0, f'private-output justrust show {RUN}')
            self.assertEqual(command[1:], ['show', RUN, '--json'])
            return subprocess.CompletedProcess([], 0, json.dumps(self.receipt))
        with patch.object(probe, 'invoke', invoke), contextlib.redirect_stdout(io.StringIO()) as result:
            if redirected:
                probe.build(self.root, 'jr', {}, 'workspace', ['--target-dir', str(self.out)], self.out)
            else:
                probe.build(self.root, 'jr', {}, 'package', ['-p', 'tool'], self.out)
            return result.getvalue()

    def test_success_excludes_raw_output_and_paths(self):
        result = self.simulate()
        self.assertIn(f'RESULT package: {RUN} hosted exit 0, 1 fresh', result)
        self.assertNotIn('private', result)
        self.assertNotIn(str(self.root), result)
        with self.assertRaisesRegex(SystemExit, 'previous release'):
            self.simulate()

    def test_accepts_worker_namespace_for_redirected_build(self):
        self.receipt['args'] = ['build', *probe.FLAGS, '--target-dir=target/justrust-darwin/' + DIGEST]
        self.assertIn('RESULT workspace:', self.simulate(redirected=True))

    def test_intel_executable_is_not_an_arm64_success(self):
        with self.assertRaisesRegex(SystemExit, 'missing fresh arm64'):
            self.simulate(cpu=0x01000007)

    def test_rejects_local_or_unrelated_receipts(self):
        for field, value in [('place', 'local'), ('cwd', '/other'), ('id', 'other'), ('args', ['check'])]:
            with self.subTest(field=field), patch.dict(self.receipt, {field: value}), \
                    self.assertRaisesRegex(SystemExit, 'could not confirm hosted request'):
                self.simulate()
            (self.folder / 'private-name').unlink()
            self.folder.rmdir()
