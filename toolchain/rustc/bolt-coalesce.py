#!/usr/bin/env python3
"""Run full BOLT training while losslessly folding exited writers' profiles.

Only ESRCH proves a PID completed. Live PIDs (including reused PIDs), zombies,
and permission errors are left alone. One supervisor owns the accumulator.
A training-only rustc proxy holds one admission slot until its completed profile
is committed. Cargo units and direct $RUSTC probes share that slot. Their backlog
is one admitted invocation plus the accumulator and its atomic replacement. This
is not a bound on arbitrary instrumented children forked internally by rustc.
"""

import argparse
import errno
import fcntl
import os
from pathlib import Path
import re
import signal
import shlex
import subprocess
import sys
import tempfile
import time

BATCH_SIZE = 8
POLL_SECONDS = 0.05


def completed(path):
    pid = int(path.name.removeprefix("prof.").removesuffix(".fdata"))
    if pid <= 0:
        raise ValueError(f"invalid profile PID: {path}")
    try:
        os.kill(pid, 0)
    except OSError as error:
        if error.errno == errno.ESRCH:
            return True
        if error.errno != errno.EPERM:
            raise
    return False


def profiles(directory):
    return sorted(directory.glob("prof.*.fdata"))


def coalesce(directory, merger):
    """Commit a bounded batch, then retire inputs. Failure never deletes inputs."""
    inputs = []
    for path in profiles(directory):
        if completed(path):
            inputs.append(path)
            if len(inputs) == BATCH_SIZE:
                break
    if not inputs:
        return False
    accumulator = directory / "accumulated.fdata"
    sources = ([accumulator] if accumulator.exists() else []) + inputs
    fd, temporary = tempfile.mkstemp(prefix=".merge-", dir=directory)
    try:
        with os.fdopen(fd, "wb") as output:
            result = subprocess.run(
                [str(merger), *map(str, sources)], stdout=output,
                stderr=subprocess.PIPE, text=True)
            # merge-fdata can exit zero after silently dropping malformed lines.
            # Replay diagnostics, then accept only its known success messages.
            # Anything new must be investigated, never treated as lossless.
            sys.stderr.write(result.stderr)
            sys.stderr.flush()
            result.check_returncode()
            for line in result.stderr.splitlines():
                if (line != "Using legacy profile format."
                        and re.fullmatch(r"Profile from [0-9]+ files merged\.", line) is None):
                    raise RuntimeError(f"untrusted merge-fdata diagnostic: {line}")
            output.flush()
            os.fsync(output.fileno())
        os.replace(temporary, accumulator)
        # Do not retry after an unlink error: some inputs may now be represented
        # both in the committed accumulator and on disk. Fail training instead.
        for path in inputs:
            path.unlink()
    finally:
        Path(temporary).unlink(missing_ok=True)
    return True


def stop_training(process):
    # Training tools may have children still writing. Stop the entire isolated
    # process group before returning any supervisor failure to bolt.sh.
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass
    # Even when the leader exited, descendants may have ignored SIGTERM.
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait()


def writer(directory, lock, command):
    """Hold admission through reap AND profile retirement, not just compilation.

    Cargo can enqueue arbitrary work, but queued wrappers cannot start rustc.
    Parents stay runnable and reap normally. The child waits for explicit admission
    so an old profile with its reused PID cannot be overwritten before detection.
    """
    with open(lock, "a") as slot:
        fcntl.flock(slot, fcntl.LOCK_EX)
        read_fd, write_fd = os.pipe()
        try:
            # Preserve Cargo's inherited jobserver descriptors through both
            # Python and exec. pass_fds=(read_fd,) would silently close them.
            os.set_inheritable(read_fd, True)
            child = subprocess.Popen(
                [sys.executable, str(Path(__file__).resolve()),
                 "--exec-writer", str(read_fd), *command], close_fds=False)
            os.close(read_fd)
            read_fd = None
            profile = directory / f"prof.{child.pid}.fdata"
            if profile.exists():
                os.close(write_fd)
                write_fd = None
                child.wait()
                raise RuntimeError(f"refusing to overwrite stale BOLT profile: {profile}")
            os.write(write_fd, b"1")
            os.close(write_fd)
            write_fd = None
            status = child.wait()
            # ESRCH is now observable by the supervisor. Do not return the slot
            # until the atomic commit and unlink have both succeeded.
            while profile.exists():
                time.sleep(POLL_SECONDS)
            return status if status >= 0 else 128 - status
        finally:
            if read_fd is not None:
                os.close(read_fd)
            if write_fd is not None:
                os.close(write_fd)


def train(directory, merger, command):
    # Put admission at RUSTC, not RUSTC_WRAPPER: build scripts invoke $RUSTC
    # directly for autocfg/rustc_version probes. pgo-train.sh selects its compiler
    # from JR_TRAIN_RUSTC, then exports RUSTC, so replace both with the same proxy.
    # Arbitrary inherited wrappers may fork instead of exec, invalidating PID
    # ownership, or retain compilers instead of allowing their profiles to flush.
    for name in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
        if os.environ.get(name):
            raise RuntimeError(f"BOLT admission requires no inherited {name}")
    compiler = os.environ.get("JR_TRAIN_RUSTC") or os.environ.get("RUSTC") or "rustc"
    with tempfile.TemporaryDirectory(prefix=".admission-", dir=directory) as gate:
        proxy = Path(gate) / "rustc"
        launch = [sys.executable, str(Path(__file__).resolve()), "--writer",
                  str(directory.resolve()), str(Path(gate) / "slot"), "--", compiler]
        proxy.write_text("#!/bin/sh\nexec " + shlex.join(launch) + ' "$@"\n')
        proxy.chmod(0o700)
        environment = dict(os.environ, RUSTC=str(proxy.resolve()),
                           JR_TRAIN_RUSTC=str(proxy.resolve()), JUSTRUST_CARGO_RESIDENT="0")
        # An explicit resident directory overrides the native Cargo kill switch.
        # Training needs every compiler to exit and emit its profile, never to
        # reuse an external daemon or its cached response.
        environment.pop("JUSTRUST_CARGO_RESIDENT_DIR", None)
        return supervise(directory, merger, command, environment)


def supervise(directory, merger, command, environment):
    process = subprocess.Popen(command, start_new_session=True, env=environment)
    try:
        while process.poll() is None:
            coalesce(directory, merger)
            time.sleep(POLL_SECONDS)
        status = process.returncode
        # Preserve training's original failure code and diagnostics. Completed
        # batches already committed remain available for diagnosis, as do inputs.
        if status:
            stop_training(process)
            return status if status > 0 else 128 - status
        while coalesce(directory, merger):
            pass
        remaining = profiles(directory)
        if remaining:
            raise RuntimeError(f"training exited with live profile writers: {remaining}")
        accumulator = directory / "accumulated.fdata"
        if not accumulator.exists():
            raise RuntimeError("training produced no completed BOLT profiles")
        # Every completed profile is represented here, including earlier batches.
        os.replace(accumulator, directory / "merged.fdata")
        return 0
    except BaseException:
        stop_training(process)
        raise


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "--exec-writer":
        fd = int(sys.argv[2])
        admitted = os.read(fd, 1)
        os.close(fd)
        if admitted != b"1":
            return 1
        os.execvp(sys.argv[3], sys.argv[3:])
    if len(sys.argv) > 1 and sys.argv[1] == "--writer":
        return writer(Path(sys.argv[2]), sys.argv[3], sys.argv[5:])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profiles", required=True, type=Path)
    parser.add_argument("--merge-fdata", required=True, type=Path)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command
    if command and command[0] == "--":
        command = command[1:]
    if not command:
        parser.error("training command required after --")

    def interrupted(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)
    try:
        return train(args.profiles, args.merge_fdata, command)
    except subprocess.CalledProcessError as error:
        print(f"bolt: profile merge failed: {error}", file=sys.stderr)
        return error.returncode if error.returncode > 0 else 128 - error.returncode
    except Exception as error:
        print(f"bolt: profile coalescing failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
