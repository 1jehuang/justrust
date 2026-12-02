#!/usr/bin/env python3
"""Run full BOLT training while losslessly folding exited writers' profiles.

Only ESRCH proves a PID completed. Live PIDs (including reused PIDs), zombies,
and permission errors are left alone. One supervisor owns the accumulator.
Storage is bounded by live writers, profiles produced during a poll/merge, and
one accumulator plus its atomic replacement, not the length of training.
"""

import argparse
import errno
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time

BATCH_SIZE = 8
POLL_SECONDS = 0.25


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


def train(directory, merger, command):
    process = subprocess.Popen(command, start_new_session=True)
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
