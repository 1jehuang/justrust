"""Offline tests: no account access or hosted workloads."""
import contextlib
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location('check_mac', Path(__file__).resolve().parents[1] / 'ci/check-hosted-mac.py')
ci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci)
probe = ci.probe
RUN = '20261210-123456789-1234'
DIGEST = 'a' * 64


def product(path, cpu=0x0100000c):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(struct.pack('<10I', 0xfeedfacf, cpu, 0, 2, 1, 8, 0, 0, 0, 8))
    path.chmod(0o700)


class HostedReleaseTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.out = self.root / 'target'
        self.receipt = dict(id=RUN, cwd=str(self.root), exit=0, place='hosted',
                            remote={'machine': 'hosted'}, args=['build', *probe.FLAGS, '-p', 'tool'])

    @property
    def folder(self):
        return self.out / probe.TARGET / 'release'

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

    def test_approved_verifier_requires_a_target_only_client_before_upload(self):
        for version in ('0.1.126', '0.1.127-alpha', 'invalid', '0.1.127', '0.2.0'):
            with self.subTest(version=version), patch('sys.argv', ['verify', '--package', 'tool', '--approve', DIGEST]), \
                    patch.object(probe.shutil, 'which', return_value='/example/justrust'), \
                    patch.object(probe, 'preview', return_value=([], DIGEST)), \
                    patch.object(probe, 'invoke') as invoke, patch.object(probe, 'staging_parent') as staging:
                invoke.return_value = subprocess.CompletedProcess([], 0, f'justrust {version}\n')
                staging.side_effect = SystemExit('staging')
                current = version in ('0.1.127', '0.2.0')
                with self.assertRaisesRegex(SystemExit, 'staging' if current else 'justrust update'):
                    probe.main()
                self.assertEqual(staging.call_count, int(current))
                invoke.assert_called_once()
                self.assertEqual(invoke.call_args.args[1], ['/example/justrust', '--version'])
                self.assertNotIn('JUSTRUST_HOST_PLATFORM', invoke.call_args.args[2])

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

    def test_approved_copy_uses_a_mirrorable_home_not_mac_system_temp(self):
        home = Path('/Users/runner')
        project = home / 'project'
        paths = {'TMPDIR': '/private/var/folders/transient', 'JCODE_SCRATCH_DIR': ''}
        with patch.dict(probe.os.environ, paths), patch.object(Path, 'home', return_value=home), \
                patch.object(Path, 'is_dir', return_value=True), \
                patch.object(Path, 'resolve', autospec=True, side_effect=lambda p: p):
            self.assertEqual(probe.staging_parent(project), home)
            for scratch in ('/private/var/tmp', '/UsersOther/me', str(project), str(project / 'sub')):
                with patch.dict(probe.os.environ, JCODE_SCRATCH_DIR=scratch):
                    self.assertEqual(probe.staging_parent(project), home)
            with patch.dict(probe.os.environ, JCODE_SCRATCH_DIR='/home/me/scratch'):
                self.assertEqual(probe.staging_parent(project), Path('/home/me/scratch'))
            with self.assertRaisesRegex(SystemExit, 'No upload'):
                probe.staging_parent(home)

    def simulate(self, cpu=0x0100000c, redirected=False, names=('private-name',)):
        def invoke(root, command, env):
            if command[1] == 'build':
                self.assertEqual(command[2], '--remote')
                self.assertNotIn('--host-platform', command)
                for name in names:
                    product(self.folder / name, cpu)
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

    def test_redirect_requires_exact_resolved_output_bytes(self):
        alias = self.root / 'alias'
        alias.symlink_to(self.root, target_is_directory=True)
        self.out /= 'release products π'
        prefix = '--target-dir=target/justrust-darwin/'
        flag = prefix + hashlib.sha256(bytes(self.out)).hexdigest()
        self.assertEqual(probe.worker_flag(alias / 'target' / self.out.name), flag)
        self.receipt['args'] = ['build', *probe.FLAGS, prefix + DIGEST]
        with self.assertRaisesRegex(SystemExit, 'could not confirm hosted request'):
            self.simulate(redirected=True, names=())
        self.receipt['args'][-1] = flag
        result = self.simulate(redirected=True, names=('private-a', 'private-b', 'private-c'))
        self.assertIn(f'RESULT workspace: {RUN} hosted exit 0, 3 fresh', result)
        self.assertNotIn('private', result)
        self.assertNotIn(str(self.out), result)

    def test_only_integer_zero_is_a_successful_receipt_exit(self):
        for status in ({'exit': False}, {'exit': 0.0}, {'exit': 1}, {'exit': None}, {}):
            self.receipt.pop('exit', None)
            self.receipt.update(status)
            with self.subTest(status=status), self.assertRaisesRegex(SystemExit, 'hosted build failed'):
                self.simulate(names=())

    def test_failure_exposes_only_numeric_os_error(self):
        for error, hint in (('28', ' (os error 28)'), ('123456789', ''), ('28 private', '')):
            failed = subprocess.CompletedProcess([], 1, f'private output (os error {error}) private path')
            with self.subTest(error=error), patch.object(probe, 'invoke', return_value=failed), \
                    contextlib.redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as failure:
                probe.build(self.root, 'jr', {}, 'package', ['-p', 'tool'], self.out)
            self.assertEqual(str(failure.exception),
                             f'RESULT package: no unambiguous build ID, client exit 1{hint}. Check locally.')

    def test_intel_executable_is_not_an_arm64_success(self):
        with self.assertRaisesRegex(SystemExit, 'missing fresh arm64'):
            self.simulate(cpu=0x01000007)

    def test_rejects_local_or_unrelated_receipts(self):
        for field, value in [('place', 'local'), ('cwd', '/other'), ('id', 'other'), ('args', ['check']),
                             ('remote', 'hosted')]:
            with self.subTest(field=field), patch.dict(self.receipt, {field: value}), \
                    self.assertRaisesRegex(SystemExit, 'could not confirm hosted request'):
                self.simulate(names=())

    def test_ci_workspace_is_random_per_run_and_shared_only_within_it(self):
        other = self.root / 'other-runner'
        other.mkdir()
        first = ci.fixture_workspace(self.root, True)
        second = ci.fixture_workspace(other, True)
        self.assertNotEqual(first.name, second.name)
        self.assertEqual(ci.fixture_workspace(self.root, False), first)
        first.rmdir()
        first.symlink_to(second, target_is_directory=True)
        with self.assertRaisesRegex(SystemExit, 'Unexpected fixture workspace'):
            ci.fixture_workspace(self.root, False)

    def test_ci_denial_cannot_run_with_a_hosted_login(self):
        with patch.dict(ci.os.environ, JCODE_API_KEY='never-send'), patch.object(ci, 'HTTPServer') as server, \
                self.assertRaisesRegex(SystemExit, 'Unexpected hosted credentials'):
            ci.simulate_denial(self.root, 'jr', self.root / 'home')
        server.assert_not_called()

    def test_ci_recovery_must_match_the_public_command_and_not_accept_stale_products(self):
        expected = 'justrust build --remote --target aarch64-apple-darwin --release'
        self.assertIn(f'`{expected}`', ci.denial('build')[:200])
        self.assertIn(expected, (ci.CI.parent / 'docs/macos-linux.md').read_text().splitlines())
        self.receipt['args'] = ['build', '--target', probe.TARGET, '--release']
        tool, smoke = self.folder / 'release-tool', self.folder / 'darwin-smoke'

        def invoke(root, command, env):
            if command[1] == 'build':
                self.assertEqual(command, expected.split())
                self.assertEqual(env['JUSTRUST_HOST_PLATFORM'], 'macos')
                product(tool)
                return subprocess.CompletedProcess([], 0, f'justrust show {RUN}')
            self.assertEqual(command[1:], ['show', RUN, '--json'])
            return subprocess.CompletedProcess([], 0, json.dumps(self.receipt))

        with patch.object(probe, 'invoke', invoke), contextlib.redirect_stdout(io.StringIO()):
            args = self.root, 'justrust', {'JUSTRUST_HOST_PLATFORM': 'macos'}, 'recovery', [], self.out
            probe.build(*args, flags=ci.RETRY)
            with self.assertRaisesRegex(SystemExit, 'Expected exactly 2'):
                ci.fixture_products(self.root)
            product(smoke)
            self.assertEqual(ci.fixture_products(self.root), [tool, smoke])
            with self.assertRaisesRegex(SystemExit, 'previous release'):
                probe.build(*args, flags=ci.RETRY)

    def test_ci_all_advice_is_intact_and_linux_tests_are_never_executed(self):
        for verb, extra in [('build', ' --release'), ('check', ''), ('clippy', ''), ('test', ' --no-run')]:
            command = f'justrust {verb} --remote --target aarch64-apple-darwin{extra}'
            self.assertIn(f'`{command}`', ci.denial(verb)[:200])
            self.assertIn('v0.1.127+', ci.denial(verb))
            self.assertNotIn('--host-platform', ci.denial(verb))
        seen = []

        def invoke(root, command, env):
            self.assertEqual(env['JUSTRUST_HOST_PLATFORM'], 'macos')
            if command[1] != 'show':
                seen.append(command)
                self.assertEqual(command[2], '--remote')
                self.assertNotIn('--host-platform', command)
                return subprocess.CompletedProcess([], 0, f'justrust show {RUN}')
            args = [seen[-1][1], *seen[-1][3:]]
            if args[0] == 'test':
                args.append('--message-format=json-render-diagnostics')
            return subprocess.CompletedProcess([], 0, json.dumps(dict(self.receipt, args=args)))

        with patch.object(probe, 'invoke', invoke), patch.object(ci, 'helper') as helper, \
                patch.object(ci, 'check_mac_defaults'), contextlib.redirect_stdout(io.StringIO()):
            ci.check_retries(self.root, 'jr', self.root)
            self.assertEqual([args[1] for args in seen], ['check', 'clippy', 'test'])
            self.assertEqual(seen[-1][3:], ['--target', probe.TARGET, '--no-run'])
            helper.return_value.collect.assert_called_once()
            helper.return_value.execute.assert_not_called()
            (self.out / probe.TARGET / 'debug').mkdir(parents=True)
            with self.assertRaisesRegex(SystemExit, 'Previous debug'):
                ci.check_retries(self.root, 'jr', self.root)

    def test_ci_rebuild_requires_the_expected_failure_then_the_right_changed_product(self):
        updated = '20261210-123456790-1235'
        for case in ('ok', 'wrong-input', 'success', 'wrong-error', 'mismatched-exit', 'damage', 'stale', 'wrong-bin'):
            work = self.root / case
            out = work / 'target/release products'
            (work / 'tool/src').mkdir(parents=True)
            src = work / 'tool/src/main.rs'
            src.write_text('fn main() {}')
            tool = out / probe.TARGET / 'release/release-tool'
            other = tool.with_name('darwin-smoke')
            for app in (tool, other, work / 'target' / probe.TARGET / 'release/release-tool'):
                product(app)
            backup = self.root / f'old-{case}'
            flags = [*probe.FLAGS, '-p', 'release-tool', '--bin', 'release-tool']

            def invoke(root, command, env):
                broken = ci.FAIL_MARKER in src.read_text()
                code = 101 if broken and case != 'success' else 0
                run = RUN if broken else updated
                if command[1] == 'show':
                    args = ['build', *flags, probe.worker_flag(out)]
                    receipt = dict(self.receipt, id=run, cwd=str(work), args=args,
                                   exit=0 if case == 'mismatched-exit' else code)
                    return subprocess.CompletedProcess([], 0, json.dumps(receipt))
                self.assertNotEqual(case, 'wrong-input')
                self.assertEqual(command, ['jr', 'build', '--remote', *flags, '--target-dir', str(out)])
                if broken and case == 'damage':
                    other.write_bytes(other.read_bytes() + b'changed')
                if not broken:
                    self.assertEqual((src.parent / 'banner.txt').read_text(), 'updated-tool')
                    if case != 'stale':
                        path = other if case == 'wrong-bin' else tool
                        path.write_bytes(path.read_bytes() + b'changed')
                marker = 'other' if case == 'wrong-error' else ci.FAIL_MARKER
                return subprocess.CompletedProcess([], code, f'{marker}\njustrust show {run}')

            pins = [ci.APPROVED, DIGEST if case == 'wrong-input' else ci.BROKEN, ci.EDITED]
            with self.subTest(case=case), patch.object(probe, 'invoke', invoke), \
                    patch.object(probe, 'preview', side_effect=[([], pin) for pin in pins]), \
                    contextlib.redirect_stdout(io.StringIO()), \
                    (contextlib.nullcontext() if case == 'ok' else self.assertRaises(SystemExit)):
                ci.rebuild(work, 'jr', out, backup)
                self.assertNotEqual(backup.read_bytes(), tool.read_bytes())

    def test_ci_recovery_preserves_both_mac_defaults(self):
        remote = self.root / 'remote/hosted-platform.json'
        setup = self.root / 'platform/config.json'
        remote.parent.mkdir()
        setup.parent.mkdir()
        for backend, preference in [('macos', 'macos'), ('linux', 'macos'), ('macos', 'linux')]:
            remote.write_text(json.dumps(backend))
            setup.write_text(json.dumps({'values': {'host-platform': preference}}))
            if backend == preference == 'macos':
                ci.check_mac_defaults(self.root)
            else:
                with self.assertRaisesRegex(SystemExit, 'original Mac preferences'):
                    ci.check_mac_defaults(self.root)

    def test_ci_sdk_requires_pinned_input_and_an_unused_output(self):
        app = self.root / 'app'
        with patch.object(probe, 'preview', return_value=([], DIGEST)), patch.object(probe, 'invoke') as invoke:
            with self.assertRaisesRegex(SystemExit, 'Unexpected SDK fixture digest'):
                ci.sdk_build(self.root, 'jr', self.root, app)
            app.symlink_to('missing')
            with self.assertRaisesRegex(SystemExit, 'Previous SDK output'):
                ci.sdk_build(self.root, 'jr', self.root, app)
            invoke.assert_not_called()

    def test_ci_sdk_requires_the_current_hosted_link_package_and_matching_output(self):
        def invoke(root, command, env):
            self.assertEqual(env.get('JUSTRUST_HOST_PLATFORM'), ci.os.getenv('JUSTRUST_HOST_PLATFORM'))
            self.assertEqual(env['JUSTRUST_REMOTE'], 'force')
            if command[1:3] == ['macos-link', 'build']:
                self.assertEqual(command[3:], ['--mac', 'local', '--target', probe.TARGET, '-p', 'darwin-smoke',
                                               '--bin', 'darwin-smoke', '--locked', '--out', str(app)])
                product(app)
                digest = hashlib.sha256(app.read_bytes()).hexdigest() if case != 'hash' else DIGEST
                text = f'justrust show {RUN}\nsending only the final SDK link package\n{digest}  {app}\n'
            elif command[1] == 'show':
                job = RUN if case != 'job' else 'other'
                args = ['rustc', f'--target={probe.TARGET}', '--bin=darwin-smoke', '--package=darwin-smoke', '--locked',
                        f'-Clink-arg=--jr-linux-first={job}']
                text = json.dumps(dict(self.receipt, args=args))
            else:
                self.assertEqual(command[1:], ['macos-link', 'inspect', self.root / 'runs' / RUN / 'macos.jrlink'])
                name = 'CoreMedia' if case != 'import' else 'CoreMediaExtra'
                text = f'{probe.TARGET} macOS 11.0.0 (run {RUN}), not linked\nframework: {name}\n'
            return subprocess.CompletedProcess([], 0, text)

        with patch.object(probe, 'preview', return_value=([], ci.SDK_APPROVED)), \
                patch.object(probe, 'invoke', invoke), contextlib.redirect_stdout(io.StringIO()):
            for case in ('ok', 'job', 'import', 'hash'):
                app = self.root / case
                with self.subTest(case=case), (contextlib.nullcontext() if case == 'ok' else self.assertRaises(SystemExit)):
                    ci.sdk_build(self.root, 'jr', self.root, app)

    def test_ci_fixture_requires_exact_products_in_both_directories(self):
        redirected = self.out / 'release products'
        folder = redirected / probe.TARGET / 'release'
        apps = [self.folder / 'release-tool', folder / 'release-tool', folder / 'darwin-smoke']
        for app in apps:
            product(app)
        self.assertEqual(ci.fixture_products(self.root, redirected), apps)
        for extra in (self.folder / 'darwin-smoke', folder / 'unexpected'):
            product(extra)
            with self.subTest(extra=extra), self.assertRaises(SystemExit):
                ci.fixture_products(self.root, redirected)
            extra.unlink()
        apps[-1].unlink()
        with self.assertRaises(SystemExit):
            ci.fixture_products(self.root, redirected)
        product(apps[-1], cpu=0x01000007)
        with self.assertRaises(SystemExit):
            ci.fixture_products(self.root, redirected)

    def test_ci_replay_requires_one_then_two_and_discloses_only_results(self):
        other = '20261210-123456790-1235'
        package = f'RESULT package: {RUN} hosted exit 0, 1 fresh arm64 executable(s)'
        workspace = f'RESULT workspace: {other} hosted exit 0, 2 fresh arm64 executable(s)'
        valid = f'{package}\n{workspace}\n'
        with contextlib.redirect_stdout(io.StringIO()) as log:
            ci.check_replay(subprocess.CompletedProcess([], 0, 'private output\n' + valid))
        self.assertEqual(log.getvalue(), valid)
        with self.assertRaisesRegex(SystemExit, r'^Owner verifier failed \(os error 28\)$'):
            ci.check_replay(subprocess.CompletedProcess([], 1, 'private path (os error 28)'))
        with self.assertRaisesRegex(SystemExit, r'^Owner verifier failed at package$'):
            ci.check_replay(subprocess.CompletedProcess([], 1, 'Verifying package release on hosted Linux...\nprivate'))
        for code, text in [(1, valid), (0, package), (0, valid + package), (0, f'{workspace}\n{package}'),
                           (0, valid.replace('1 fresh', '2 fresh')), (0, valid.replace('2 fresh', '1 fresh')),
                           (0, valid.replace(other, RUN)), (0, valid.replace('exit 0', 'exit 1'))]:
            with self.subTest(code=code, text=text), self.assertRaises(SystemExit):
                ci.check_replay(subprocess.CompletedProcess([], code, text))
