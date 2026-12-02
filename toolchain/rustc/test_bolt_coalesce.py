#!/usr/bin/env python3
"""Native merge-fdata regressions: python3 toolchain/rustc/test_bolt_coalesce.py."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("coalescer", ROOT / "bolt-coalesce.py")
coalescer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(coalescer)
MERGER = ROOT / "build/bolt/bin/merge-fdata"


class Coalescing(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        if not MERGER.is_file():
            self.fail(f"native merge-fdata required at {MERGER}")

    def profile(self, count, pid=None):
        if pid is None:
            child = subprocess.Popen([sys.executable, "-c", "pass"])
            child.wait()
            pid = child.pid
        path = self.directory / f"prof.{pid}.fdata"
        path.write_text(f"1 foo 0 1 foo 4 0 {count}\n1 bar 0 1 bar 8 2 {count * 3}\n")
        return path

    def merged(self, inputs):
        return subprocess.check_output([str(MERGER), *map(str, inputs)])

    def run_helper(self, code, merger=MERGER):
        return subprocess.run([
            sys.executable, str(ROOT / "bolt-coalesce.py"),
            "--profiles", str(self.directory), "--merge-fdata", str(merger),
            "--", sys.executable, "-c", code,
        ], capture_output=True, text=True, timeout=30,
            env=dict(os.environ, JR_TRAIN_RUSTC=sys.executable))

    def test_native_associative_counts_and_bounded_batches(self):
        inputs = [self.profile(count) for count in range(1, 26)]
        baseline = self.merged(inputs)
        count = len(inputs)
        self.assertTrue(coalescer.coalesce(self.directory, MERGER))
        self.assertEqual(len(coalescer.profiles(self.directory)), count - coalescer.BATCH_SIZE)
        while coalescer.coalesce(self.directory, MERGER):
            pass
        actual = self.merged([self.directory / "accumulated.fdata"])
        self.assertEqual(sorted(actual.splitlines()), sorted(baseline.splitlines()))
        self.assertIn(b"1 foo 0 1 foo 4 0 325", actual)
        self.assertIn(b"1 bar 0 1 bar 8 50 975", actual)

    def test_active_writer_untouched(self):
        writer = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
        self.addCleanup(lambda: (writer.terminate(), writer.wait()))
        active = self.profile(99, writer.pid)
        before = active.read_bytes()
        self.profile(7)
        self.assertTrue(coalescer.coalesce(self.directory, MERGER))
        self.assertEqual(active.read_bytes(), before)
        self.assertFalse(coalescer.coalesce(self.directory, MERGER))
        self.assertNotIn(b"99", (self.directory / "accumulated.fdata").read_bytes())

    def test_native_merge_failure_keeps_inputs_and_accumulator(self):
        self.profile(3)
        coalescer.coalesce(self.directory, MERGER)
        accumulator = self.directory / "accumulated.fdata"
        before = accumulator.read_bytes()
        broken = self.profile(5)
        broken.write_text("not a valid BOLT profile\n")
        with self.assertRaises(subprocess.CalledProcessError):
            coalescer.coalesce(self.directory, MERGER)
        self.assertEqual(accumulator.read_bytes(), before)
        self.assertEqual(broken.read_text(), "not a valid BOLT profile\n")
        self.assertEqual(list(self.directory.glob(".merge-*")), [])

    def test_exit_zero_truncation_warnings_preserve_every_input(self):
        self.profile(3)
        coalescer.coalesce(self.directory, MERGER)
        accumulator = self.directory / "accumulated.fdata"
        before = accumulator.read_bytes()
        for fields in (2, 5, 9):
            with self.subTest(fields=fields):
                source = self.profile(7)
                source.write_text(source.read_text() + " ".join(["1"] * fields) + "\n")
                original = source.read_bytes()
                native = subprocess.run([str(MERGER), str(source)], capture_output=True)
                self.assertEqual(native.returncode, 0)
                self.assertIn(b"ignoring malformed entry", native.stderr)
                with self.assertRaisesRegex(RuntimeError, "untrusted merge-fdata diagnostic"):
                    coalescer.coalesce(self.directory, MERGER)
                self.assertEqual(source.read_bytes(), original)
                self.assertEqual(accumulator.read_bytes(), before)
                self.assertEqual(list(self.directory.glob(".merge-*")), [])
                source.unlink()

    def test_background_exit_zero_warning_fails_training(self):
        source = self.profile(7)
        source.write_text(source.read_text() + "1 foo\n")
        original = source.read_bytes()
        result = self.run_helper("import time; time.sleep(3)")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ignoring malformed entry with 2 fields", result.stderr)
        self.assertIn("untrusted merge-fdata diagnostic", result.stderr)
        self.assertEqual(source.read_bytes(), original)
        self.assertFalse((self.directory / "merged.fdata").exists())
        self.assertFalse((self.directory / "accumulated.fdata").exists())

    def test_atomic_replace_failure_keeps_inputs(self):
        source = self.profile(9)
        with mock.patch.object(coalescer.os, "replace", side_effect=OSError("disk error")):
            with self.assertRaises(OSError):
                coalescer.coalesce(self.directory, MERGER)
        self.assertTrue(source.exists())
        self.assertFalse((self.directory / "accumulated.fdata").exists())

    def test_final_merge_includes_accumulator_and_final_profiles(self):
        self.profile(3)
        coalescer.coalesce(self.directory, MERGER)
        code = ("import os,pathlib; "
                f"d=pathlib.Path({str(self.directory)!r}); "
                "(d / ('prof.%s.fdata' % os.getpid())).write_text('1 foo 0 1 foo 4 0 7\\n')")
        result = self.run_helper(code)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 foo 0 1 foo 4 0 10", (self.directory / "merged.fdata").read_text())
        self.assertEqual(coalescer.profiles(self.directory), [])

    def test_streaming_coalesces_before_training_exits(self):
        code = (
            "import subprocess,sys,time,pathlib; "
            f"d=pathlib.Path({str(self.directory)!r}); "
            "writer=\"import os,pathlib; \" + "
            "f\"d=pathlib.Path({str(d)!r}); \" + "
            "\"(d / ('prof.%s.fdata' % os.getpid())).write_text('1 foo 0 1 foo 4 0 1\\\\n')\"; "
            "[subprocess.run([sys.executable,'-c',writer],check=True) for _ in range(20)]; "
            "time.sleep(2); "
            "assert (d / 'accumulated.fdata').exists(), 'not coalesced during training'; "
            "assert len(list(d.glob('prof.*.fdata'))) < 8, 'backlog not drained'"
        )
        result = self.run_helper(code)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 foo 0 1 foo 4 0 20", (self.directory / "merged.fdata").read_text())

    def test_direct_rustc_probe_burst_bounds_backlog_until_slow_merge_commits(self):
        slow = self.directory / "slow merger"
        slow.write_text("#!/bin/sh\nsleep 0.08\nexec " + str(MERGER) + ' "$@"\n')
        slow.chmod(0o700)
        # Twenty-four direct $RUSTC probes are queued simultaneously, bypassing
        # Cargo wrappers exactly as autocfg/rustc_version build scripts do. Each
        # compiler asserts that no previous writer's profile remains at startup.
        compiler = (
            "import os,pathlib; "
            f"d=pathlib.Path({str(self.directory)!r}); "
            "assert not list(d.glob('prof.*.fdata')), 'producer admitted before commit'; "
            "(d / ('prof.%s.fdata' % os.getpid())).write_text('1 foo 0 1 foo 4 0 1\\n')"
        )
        code = (
            "import os,subprocess,sys; "
            "assert os.environ['RUSTC'] == os.environ['JR_TRAIN_RUSTC']; "
            "assert os.environ['JUSTRUST_CARGO_RESIDENT'] == '0'; "
            "assert 'JUSTRUST_CARGO_RESIDENT_DIR' not in os.environ; "
            f"cmd=[os.environ['RUSTC'],'-c',{compiler!r}]; "
            "children=[subprocess.Popen(cmd) for _ in range(24)]; "
            "statuses=[child.wait() for child in children]; "
            "assert statuses == [0]*24, statuses"
        )
        with mock.patch.dict(os.environ, {"JUSTRUST_CARGO_RESIDENT": "1",
                                          "JUSTRUST_CARGO_RESIDENT_DIR": "/must-not-reuse"}):
            result = self.run_helper(code, merger=slow)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 foo 0 1 foo 4 0 24", (self.directory / "merged.fdata").read_text())
        self.assertEqual(coalescer.profiles(self.directory), [])
        self.assertEqual(list(self.directory.glob(".admission-*")), [])

    def test_direct_rustc_preserves_arguments_output_status_and_jobserver(self):
        compiler = (
            "import os,pathlib,sys; "
            "assert sys.argv[1] == 'argument with spaces'; "
            "os.fstat(int(sys.argv[2])); "
            f"d=pathlib.Path({str(self.directory)!r}); "
            "(d / ('prof.%s.fdata' % os.getpid())).write_text('1 foo 0 1 foo 4 0 9\\n'); "
            "print('compiler stdout'); print('compiler stderr',file=sys.stderr); sys.exit(37)"
        )
        code = f"""
import os, subprocess
# pgo-train.sh resets RUSTC from JR_TRAIN_RUSTC, so exercise that boundary too.
os.environ['RUSTC'] = os.environ['JR_TRAIN_RUSTC']
read_fd, write_fd = os.pipe()
try:
    result = subprocess.run([os.environ['RUSTC'], '-c', {compiler!r},
                             'argument with spaces', str(read_fd)],
                            pass_fds=(read_fd,), capture_output=True, text=True)
    assert result.returncode == 37, result
    assert result.stdout == 'compiler stdout\\n', result.stdout
    assert result.stderr == 'compiler stderr\\n', result.stderr
finally:
    os.close(read_fd)
    os.close(write_fd)
"""
        result = self.run_helper(code)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 foo 0 1 foo 4 0 9", (self.directory / "merged.fdata").read_text())

    def test_admission_preserves_cargo_jobserver_descriptors(self):
        read_fd, write_fd = os.pipe()
        try:
            os.set_inheritable(read_fd, True)
            status = coalescer.writer(
                self.directory, self.directory / "slot",
                [sys.executable, "-c", f"import os; os.fstat({read_fd})"])
            self.assertEqual(status, 0)
        finally:
            os.close(read_fd)
            os.close(write_fd)

    def test_admission_rejects_pid_reuse_before_child_exec(self):
        source = self.profile(19)
        original = source.read_bytes()
        child = mock.Mock(pid=int(source.stem.split(".")[1]))
        with mock.patch.object(coalescer.subprocess, "Popen", return_value=child):
            with self.assertRaisesRegex(RuntimeError, "stale BOLT profile"):
                coalescer.writer(self.directory, self.directory / "slot", ["unused"])
        child.wait.assert_called_once()
        self.assertEqual(source.read_bytes(), original)

    def test_inherited_wrappers_cannot_bypass_admission(self):
        for name in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
            with self.subTest(name=name), mock.patch.dict(os.environ, {name: "/wrapper"}):
                with self.assertRaisesRegex(RuntimeError, name):
                    coalescer.train(self.directory, MERGER, ["unused"])

    def test_training_signal_status(self):
        result = self.run_helper("import os,signal; os.kill(os.getpid(), signal.SIGTERM)")
        self.assertEqual(result.returncode, 143, result.stderr)

    def test_training_failure_status_and_diagnostics(self):
        result = self.run_helper("import sys; print('training error', file=sys.stderr); sys.exit(37)")
        self.assertEqual(result.returncode, 37, result.stderr)
        self.assertIn("training error", result.stderr)
        self.assertFalse((self.directory / "merged.fdata").exists())

    def test_background_merge_failure_propagates_and_stops_training(self):
        source = self.profile(1)
        source.write_text("not a valid BOLT profile\n")
        marker = self.directory / "should-not-finish"
        result = self.run_helper(
            f"import time,pathlib; time.sleep(3); pathlib.Path({str(marker)!r}).touch()")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("profile merge failed", result.stderr)
        self.assertTrue(source.exists())
        self.assertFalse(marker.exists())
        self.assertFalse((self.directory / "merged.fdata").exists())

    def test_final_live_writer_fails_without_deleting(self):
        source = self.profile(7, os.getpid())
        result = self.run_helper("pass")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("live profile writers", result.stderr)
        self.assertTrue(source.exists())
        self.assertFalse((self.directory / "merged.fdata").exists())


if __name__ == "__main__":
    unittest.main()
