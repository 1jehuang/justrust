#!/usr/bin/env python3
"""Verify two Apple Silicon release builds on your own JustRust hosted account.

Run at a trusted, self-contained Git workspace root using JustRust >= 0.1.127.
Start without --approve. Review the listed working-tree files for secrets and
confirm that everything needed is included. Nothing is submitted by default.
--approve DIGEST authorizes two ordinary remote builds of that snapshot using
your quota. The build service receives the files. No support grant is opened.
Build scripts run on hosted Linux. Binaries are checked, not run, and discarded
with the temporary copy. Share only the two RESULT lines, not the preview.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
import tempfile

TARGET = 'aarch64-apple-darwin'
FLAGS = ['--release', '--locked', '--target', TARGET]
RUN_ID = r'20[0-9]{6}-[0-9]{9}-[0-9]+'


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def invoke(root, command, env):
    return subprocess.run(command, cwd=root, env=env, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, encoding='utf-8', errors='replace')


def preview(root, cli, env):
    result = invoke(root, [cli, 'support', 'preview'], env)
    lines = result.stdout.splitlines()
    require(result.returncode == 0 and len(lines) >= 4,
            'Preview failed. Check justrust support preview locally. No upload.')
    match = re.fullmatch(r'(\d+) tracked files, \d+ bytes, SHA-256 ([0-9a-f]{64})', lines[-2])
    paths = lines[:-2]
    require(match and int(match[1]) == len(paths) and 'Cargo.lock' in paths and 'Cargo.toml' in paths,
            'Unexpected preview format. No upload.')
    return paths, match[2]


def staging_parent(root):
    # Ordinary hosted Linux mirrors keep the client's absolute path. macOS's
    # default temporary directory resolves under /private/var, which the worker
    # cannot create. Never nest the approved copy inside the original checkout.
    for candidate in (os.getenv('JCODE_SCRATCH_DIR'), Path.home()):
        if not candidate:
            continue
        parent = Path(candidate).resolve()
        if (str(parent).startswith(('/Users/', '/home/')) and parent.is_dir()
                and parent != root and root not in parent.parents):
            return parent
    raise SystemExit('Use a home or scratch directory under /Users or /home outside the project. No upload.')


def stage(source, dest, paths, digest, cli, env):
    # Never send the invoking checkout, its untracked files or its Git directory.
    for name in paths:
        rel = Path(name)
        require(rel.parts and not rel.is_absolute() and not {'.git', '..', 'target'} & set(rel.parts),
                'Unsupported path in preview. No upload.')
        src = source / rel
        info = src.lstat()
        require(src.resolve() == src and stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                and info.st_size <= 8 << 20, 'Source changed or is not a regular file. No upload.')
        copy = dest / rel
        copy.parent.mkdir(parents=True, exist_ok=True)
        with src.open('rb') as f, copy.open('xb') as out:
            shutil.copyfileobj(f, out)
        copy.chmod(info.st_mode & 0o777)
    for args in (['init', '-q', '--template='], ['add', '-f', '--all']):
        require(invoke(dest, ['git', *args], env).returncode == 0, 'Cannot stage inputs. No upload.')
    (dest / '.git/info').mkdir(exist_ok=True)
    (dest / '.git/info/exclude').write_text('/target/\n')
    require(preview(dest, cli, env) == (paths, digest), 'Snapshot changed. Review again. No upload.')


def arm64_executable(path):
    if path.is_symlink() or not path.is_file() or not os.access(path, os.X_OK):
        return False
    with path.open('rb') as f:
        header = f.read(32)
    if len(header) != 32:
        return False
    magic, cpu, _, kind, commands, size, _, _ = struct.unpack('<8I', header)
    return ((magic, cpu, kind) == (0xfeedfacf, 0x0100000c, 2)
            and 0 < commands <= size // 8 and 32 + size <= path.stat().st_size)


def worker_flag(output):
    # DarwinOutput::worker_flag hashes the resolved Unix path bytes, not the profile directory.
    digest = hashlib.sha256(os.fsencode(output.resolve())).hexdigest()
    return f'--target-dir=target/justrust-darwin/{digest}'


def os_error_hint(text):
    error = re.search(r'\(os error ([1-9][0-9]{0,2})\)', text)
    return f' (os error {int(error[1])})' if error else ''


def hosted_receipt(root, cli, env, label, result, *, expected_exit=0):
    ids = set(re.findall(rf'justrust show ({RUN_ID})\b', result.stdout))
    hint = os_error_hint(result.stdout)
    require(len(ids) == 1,
            f'RESULT {label}: no unambiguous build ID, client exit {result.returncode}{hint}. Check locally.')
    run_id, = ids
    record = invoke(root, [cli, 'show', run_id, '--json'], env)
    require(not record.returncode, f'RESULT {label}: {run_id} missing receipt.')
    r = json.loads(record.stdout)
    require(isinstance(r, dict) and isinstance(r.get('args'), list) and r.get('id') == run_id
            and r.get('cwd') == str(root) and r.get('place') == 'hosted'
            and isinstance(r.get('remote'), dict) and r['remote'].get('machine') == 'hosted',
            f'RESULT {label}: {run_id} could not confirm hosted request.')
    status = 'hosted build failed' if expected_exit == 0 else 'unexpected build exit'
    require(result.returncode == expected_exit and type(r.get('exit')) is int and r['exit'] == expected_exit,
            f'RESULT {label}: {run_id} {status}{hint}. Inspect justrust log {run_id} privately.')
    return run_id, r['args']


def build(root, cli, env, label, extra, output, *, flags=FLAGS):
    folder = output / TARGET / 'release'
    require(not folder.exists() and not folder.is_symlink(), 'Unexpected previous release directory.')
    expected = ['build', *flags] + ([worker_flag(output)] if label == 'workspace' else extra)
    print(f'Verifying {label} release on hosted Linux...', flush=True)
    result = invoke(root, [cli, 'build', '--remote', *flags, *extra], env)
    run_id, args = hosted_receipt(root, cli, env, label, result)
    require(args == expected, f'RESULT {label}: {run_id} could not confirm hosted request.')
    count = (sum(arm64_executable(f) for f in folder.iterdir())
             if folder.is_dir() and folder.resolve() == folder else 0)
    require(count, f'RESULT {label}: {run_id} missing fresh arm64 executable.')
    print(f'RESULT {label}: {run_id} hosted exit 0, {count} fresh arm64 executable(s)', flush=True)


def check_version(root, cli, env):
    # An older binary could still act on a saved native Mac preference.
    result = invoke(root, [cli, '--version'], env)
    version = re.fullmatch(r'justrust ([0-9]+)\.([0-9]+)\.([0-9]+)', result.stdout.strip())
    require(not result.returncode and version and tuple(map(int, version.groups())) >= (0, 1, 127),
            'Run justrust update to install v0.1.127 or newer. No upload.')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--package', required=True, help='Cargo release-tool package with a binary')
    parser.add_argument('--approve', help='SHA-256 shown by the offline preview, authorizes both hosted builds')
    args = parser.parse_args()
    require(re.fullmatch(r'[a-zA-Z0-9_][a-zA-Z0-9_-]*', args.package), 'Expected a Cargo package name.')
    cli = shutil.which('justrust')
    require(cli and os.path.isabs(cli), 'Install JustRust and verify your PATH.')
    root = Path.cwd().resolve()
    env = {k: v for k, v in os.environ.items() if not k.startswith(('GIT_', 'JUSTRUST_', 'CARGO_'))
           or k == 'JUSTRUST_HOME'}
    env.update(JUSTRUST_NO_UPDATE='1', JUSTRUST_NO_TELEMETRY='1',
               JUSTRUST_REMOTE_REQUIRED='1',
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', GIT_ALLOW_PROTOCOL='')
    paths, digest = preview(root, cli, env)
    if args.approve is None:
        print('\n'.join(paths))
        print(f'Offline only. Review these {len(paths)} files for secrets and completeness.')
        print('To authorize two hosted builds, repeat with --approve', digest)
        return
    require(args.approve == digest, 'Approval does not match the current preview. No upload.')
    check_version(root, cli, env)
    with tempfile.TemporaryDirectory(prefix='mac-release-', dir=staging_parent(root)) as tmp:
        work = Path(tmp).resolve()
        stage(root, work, paths, digest, cli, env)
        status = invoke(work, [cli, 'remote', 'status', '--json'], env)
        require(not status.returncode and json.loads(status.stdout).get('backend') == 'hosted',
                'Select JustRust hosted on your own account first. No project uploaded.')
        build(work, cli, env, 'package', ['-p', args.package], work / 'target')
        require(preview(work, cli, env) == (paths, digest), 'Inputs changed after the first build.')
        out = work / 'target' / 'release products'
        build(work, cli, env, 'workspace', ['--target-dir', str(out)], out)


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError) as err:
        raise SystemExit(f'Verification stopped ({type(err).__name__}). Inspect the project and CLI locally.')
