#!/usr/bin/env python3
"""Native resident body-edit regression tests against an explicitly supplied compiler.

JR_TEST_RESIDENT_RUSTC=/absolute/path/to/rustc python3 scripts/test_resident_body.py
No Cargo invocation, installation, compiler promotion, or benchmark substitution.
"""
import array
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import threading
import unittest


class Worker:
    def __init__(self, compiler, directory, emit, codegen_units=1, query_cost=False,
                 rss_limit_mb=None):
        self.directory = Path(directory)
        self.socket_path = self.directory / 'worker.sock'
        self.listener = socket.socket(socket.AF_UNIX)
        self.listener.bind(str(self.socket_path))
        self.listener.listen()
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(('JUSTRUST_', 'CARGO_', 'RUST'))
               and k not in ('MAKEFLAGS', 'MFLAGS')}
        env['JUSTRUST_RUSTC_RESIDENT_CARGO_FD'] = str(self.listener.fileno())
        if query_cost:
            env['JUSTRUST_CARGO_RESIDENT_QUERY_COST'] = '1'
        if rss_limit_mb is not None:
            env['JUSTRUST_CARGO_RESIDENT_RSS_LIMIT_MB'] = str(rss_limit_mb)
        self.process = subprocess.Popen(
            [compiler, '--jr-resident-cargo'], cwd=directory, env=env,
            pass_fds=(self.listener.fileno(),), start_new_session=True,
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        self.args = ['--edition=2021', '--crate-name=probe', '--test',
                     '--emit=' + emit, f'-Ccodegen-units={codegen_units}',
                     '-Cincremental=' + str(self.directory / 'incremental'),
                     'probe.rs', '-o', 'probe']
        self.closed = False
        self.env = env.copy()
        self.env.pop('JUSTRUST_RUSTC_RESIDENT_CARGO_FD')
        self.sequence = 0
        self.emit = emit

    def close(self):
        if self.closed:
            return
        self.closed = True
        if self.process.poll() is None:
            os.killpg(self.process.pid, signal.SIGTERM)
        self.process.wait(timeout=10)
        self.process.stderr.close()
        self.listener.close()
        self.socket_path.unlink(missing_ok=True)

    def request(self, source):
        (self.directory / 'probe.rs').write_text(source)
        outputs = [bytearray(), bytearray()]
        writers = []
        threads = []
        for output in outputs:
            reader, writer = os.pipe()
            writers.append(writer)

            def drain(fd=reader, dest=output):
                with os.fdopen(fd, 'rb') as stream:
                    dest.extend(stream.read())

            thread = threading.Thread(target=drain)
            thread.start()
            threads.append(thread)
        try:
            with socket.socket(socket.AF_UNIX) as peer:
                peer.settimeout(60)
                peer.connect(str(self.socket_path))
                self.sequence += 1
                payload = json.dumps({'id': self.sequence, 'args': self.args}).encode() + b'\n'
                peer.sendmsg([payload], [(socket.SOL_SOCKET, socket.SCM_RIGHTS,
                                          array.array('i', writers))])
                for writer in writers:
                    os.close(writer)
                writers.clear()
                ready = peer.recv(1)
                if ready != b'R':
                    raise AssertionError(f'resident admission refused: {ready!r}')
                peer.sendall(b'C')
                with peer.makefile('rb') as stream:
                    result = json.loads(stream.readline())
        finally:
            for writer in writers:
                os.close(writer)
            for thread in threads:
                thread.join(timeout=65)
                if thread.is_alive():
                    raise AssertionError('resident compiler kept output pipe open')
        return result, b''.join(outputs).decode(errors='replace')

    def run_binary(self, expected, secondary='--other-initial'):
        return subprocess.run([str(self.directory / 'probe'), '--nocapture'],
                              env={**os.environ, 'JR_EXPECT': expected,
                                   'JR_SECONDARY_EXPECT': secondary},
                              capture_output=True, text=True, timeout=30)


def source(value, closure):
    body = (f'[(on, "{value}")].into_iter()'
            '.filter_map(|(on, flag)| on.then_some(flag)).collect()'
            if closure else f'if on {{ ["{value}"].into_iter().collect() }} else {{ Vec::new() }}')
    return ("fn reexec_args_for(on: bool) -> Vec<&'static str> { " + body + ' }\n'
            '#[test] fn semantic_result() {\n'
            'let expected = std::env::var("JR_EXPECT").unwrap();\n'
            'assert_eq!(reexec_args_for(true), [expected.as_str()]);\n'
            'assert!(reexec_args_for(false).is_empty());\n}\n')


@unittest.skipUnless(os.environ.get('JR_TEST_RESIDENT_RUSTC'),
                     'set JR_TEST_RESIDENT_RUSTC to an already built compiler')
class NativeBodyTests(unittest.TestCase):
    def exercise(self, closure, emit, codegen_units=1):
        compiler = str(Path(os.environ['JR_TEST_RESIDENT_RUSTC']).resolve(strict=True))
        with tempfile.TemporaryDirectory(prefix='jr-body-') as directory:
            worker = Worker(compiler, directory, emit, codegen_units)
            self.addCleanup(worker.close)
            initial, output = worker.request(source('--jarvis', closure))
            self.assertEqual(initial['status'], 0, output)
            self.assertEqual(initial.get('body_fastpath'), 'parked-initial', initial)
            for value in ('--jervis', '--jorvis', '--jarvis'):
                result, output = worker.request(source(value, closure))
                self.assertEqual(result['status'], 0, output)
                self.assertEqual(result.get('body_fastpath'),
                                 'body-relink-ok' if emit == 'link' else 'body-recheck-ok',
                                 (result, output))
                if emit == 'link':
                    run = worker.run_binary(value)
                    self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            invalid = source('--invalid', closure).replace('on.then_some(flag)', 'on.then_some(42)')
            if not closure:
                invalid = invalid.replace('["--invalid"]', '[42]')
            result, output = worker.request(invalid)
            self.assertNotEqual(result['status'], 0, result)
            self.assertIn('error[E', output)
            self.assertIn('probe.rs (resident #', output)
            result, output = worker.request(source('--recovered', closure))
            self.assertEqual(result['status'], 0, output)
            self.assertEqual(result.get('body_fastpath'),
                             'body-relink-ok' if emit == 'link' else 'body-recheck-ok',
                             (result, output))
            if emit == 'link':
                run = worker.run_binary('--recovered')
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)

    def test_default_and_explicit_rss_budgets_are_reported(self):
        compiler = str(Path(os.environ['JR_TEST_RESIDENT_RUSTC']).resolve(strict=True))
        for limit_mb in (None, 512):
            with self.subTest(limit_mb=limit_mb), tempfile.TemporaryDirectory(prefix='jr-body-') as directory:
                worker = Worker(compiler, directory, 'link', rss_limit_mb=limit_mb)
                self.addCleanup(worker.close)
                result, output = worker.request(source('--budget', False))
                self.assertEqual(result['status'], 0, output)
                if limit_mb is None:
                    # Auto cap: MemTotal/6 clamped to [4, 12] GiB.
                    total = int(next(l.split()[1] for l in open('/proc/meminfo') if l.startswith('MemTotal:'))) * 1024
                    expected = min(max(total // 6, 4 << 30), 12 << 30)
                    self.assertEqual(result['rss_limit_bytes'], expected)
                else:
                    self.assertEqual(result['rss_limit_bytes'], limit_mb * 1024**2)
                self.assertFalse(result['retire'], result)

    def test_link_repeated_plain_edits_and_error_recovery(self):
        self.exercise(False, 'link')

    def test_link_repeated_closure_edits_and_error_recovery(self):
        self.exercise(True, 'link')

    def test_link_closure_body_semantic_edit(self):
        self.exercise_semantic_edit_and_restart(1)

    def test_link_multiple_cgus_semantic_edit_and_restart(self):
        self.exercise_semantic_edit_and_restart(16)

    def test_link_query_cost_recovery_and_restart(self):
        self.exercise_semantic_edit_and_restart(1, query_cost=True)

    def assert_resident_phases(self, result):
        cost = result.get('query_cost')
        self.assertIsInstance(cost, dict, result)
        self.assertIs(cost.get('enabled'), True, cost)
        phases = {row['name']: row for row in cost.get('phases', [])}
        for suffix in ('classify', 'check', 'mono_graph', 'codegen_unit', 'link'):
            name = 'resident_body::' + suffix
            self.assertIn(name, phases, cost)
            self.assertGreater(phases[name]['count'], 0, phases[name])
            self.assertGreater(phases[name]['nanos'], 0, phases[name])

    def exercise_semantic_edit_and_restart(self, codegen_units, query_cost=False):
        compiler = str(Path(os.environ['JR_TEST_RESIDENT_RUSTC']).resolve(strict=True))
        with tempfile.TemporaryDirectory(prefix='jr-body-') as directory:
            worker = Worker(compiler, directory, 'link', codegen_units, query_cost=query_cost)
            self.addCleanup(worker.close)
            initial_source = source('--initial', True).replace(
                'assert!(reexec_args_for(false).is_empty());',
                'assert!(reexec_args_for(false).is_empty());\n'
                'assert_eq!(independent_result(), std::env::var("JR_SECONDARY_EXPECT").unwrap());')
            initial_source += ('\nfn independent_result() -> &\'static str '
                               '{ "--other-initial" }\n')
            Path(directory, 'probe.rs').write_text(initial_source)
            # Seed a finalized cache before parking. Terminating a parked
            # compiler need not finalize its new incremental session, so an
            # unseeded test could accidentally exercise only cold rebuilds.
            seeded = subprocess.run([compiler, *worker.args], cwd=directory,
                                    env=worker.env, capture_output=True,
                                    text=True, timeout=120)
            self.assertEqual(seeded.returncode, 0, seeded.stdout + seeded.stderr)
            result, output = worker.request(initial_source)
            self.assertEqual(result['status'], 0, output)
            # Initial object paths can be hard links into incremental state.
            # A resident relink must not modify any of those persisted bytes.
            baseline = {path: hashlib.sha256(path.read_bytes()).digest()
                        for path in Path(directory, 'incremental').rglob('*')
                        if path.is_file() and path.suffix in ('.o', '.bc')}
            self.assertTrue(baseline, 'no incremental artifacts to protect')

            def assert_baseline_unchanged():
                for path, digest in baseline.items():
                    self.assertTrue(path.is_file(), f'baseline artifact removed: {path}')
                    self.assertEqual(hashlib.sha256(path.read_bytes()).digest(), digest,
                                     f'baseline artifact overwritten: {path}')

            for value in ('--closure-edit-one', '--closure-edit-two', '--closure-edit-three'):
                changed = initial_source.replace('on.then_some(flag)', f'on.then_some("{value}")')
                result, output = worker.request(changed)
                self.assertEqual(result['status'], 0, output)
                self.assertEqual(result.get('body_fastpath'), 'body-relink-ok', (result, output))
                if query_cost:
                    self.assert_resident_phases(result)
                run = worker.run_binary(value)
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
                assert_baseline_unchanged()
                invalid = initial_source.replace('on.then_some(flag)', 'on.then_some(42)')
                result, output = worker.request(invalid)
                self.assertNotEqual(result['status'], 0, result)
                self.assertIn('error[E', output)
                assert_baseline_unchanged()
            # Restore precisely the last successful source, not a new valid
            # body. Failed checking may have left live queries poisoned even
            # though the disk contents now match the last-good source index.
            result, output = worker.request(changed)
            self.assertEqual(result['status'], 0, output)
            self.assertEqual(result.get('body_fastpath'), 'body-relink-ok', (result, output))
            if query_cost:
                self.assert_resident_phases(result)
            run = worker.run_binary(value)
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            assert_baseline_unchanged()
            # An edit to an independent eligible function must also succeed:
            # it must not encounter stale errors from the recovered closure.
            changed = changed.replace('"--other-initial"', '"--other-edited"')
            result, output = worker.request(changed)
            self.assertEqual(result['status'], 0, output)
            self.assertEqual(result.get('body_fastpath'), 'body-relink-ok', (result, output))
            if query_cost:
                self.assert_resident_phases(result)
            run = worker.run_binary(value, '--other-edited')
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            assert_baseline_unchanged()
            worker.close()
            # A fresh ordinary compiler must safely reuse the same incremental
            # cache, both for the edited source and the original green graph.
            for text, expected, secondary in ((changed, value, '--other-edited'),
                                              (initial_source, '--initial', '--other-initial')):
                Path(directory, 'probe.rs').write_text(text)
                compiled = subprocess.run([compiler, *worker.args], cwd=directory,
                                          env=worker.env, capture_output=True,
                                          text=True, timeout=120)
                self.assertEqual(compiled.returncode, 0, compiled.stdout + compiled.stderr)
                run = worker.run_binary(expected, secondary)
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            restarted = Worker(compiler, directory, 'link', codegen_units, query_cost=query_cost)
            self.addCleanup(restarted.close)
            result, output = restarted.request(changed)
            self.assertEqual(result['status'], 0, output)
            run = restarted.run_binary(value, '--other-edited')
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)

    def test_link_multiple_cgus_repeated_closure_edits(self):
        self.exercise(True, 'link', codegen_units=16)

    def test_metadata_repeated_closure_edits_and_error_recovery(self):
        self.exercise(True, 'metadata')


if __name__ == '__main__':
    unittest.main()
