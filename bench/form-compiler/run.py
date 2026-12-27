#!/usr/bin/env python3
"""Check the Form plan, then exercise its exact assembly in a hosted Rust test."""
import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
MODULES = 'Policy Check Arena Parse Emit Shape Session'
PROFILE = '5dde6c9dfef54baefa897c3696d27cf5e428eee4689f921551e7dbe4cd11db69'


def checked(form, work, out):
    profile = (HERE / 'Architecture.form').read_bytes()
    if hashlib.sha256(profile).hexdigest() != PROFILE:
        raise SystemExit('Architecture.form is not the reviewed plan')
    out.mkdir()
    pin = f'2:{PROFILE} {MODULES}'
    result = subprocess.run([form, '--assembly-set', '--architecture', pin,
                             HERE / 'Policy.form', out], cwd=work, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if result.returncode:
        raise SystemExit(result.stdout)
    assemblies = {x.stem for x in out.glob('*.s')}
    if assemblies != set(MODULES.split()):
        raise SystemExit(f'Incomplete assembly set: {assemblies}')
    for line in result.stdout.splitlines():
        if line.startswith(('work jrReady ', 'work jrSameAbi ')):
            print(line)
    print('Checked Form v2:', MODULES, flush=True)


def package(root):
    # No compiler, interpreter, target selection or graph logic lives here.
    (root / 'Cargo.toml').write_text('''[package]
name = "form-pilot"
version = "0.1.0"
edition = "2024"
[workspace]
[lib]
path = "host.rs"
[profile.release]
overflow-checks = false
''')
    (root / 'Cargo.lock').write_text('''version = 4

[[package]]
name = "form-pilot"
version = "0.1.0"
''')
    for file in ['host.rs', 'build.rs', 'cases.rs']:
        shutil.copyfile(HERE / file, root / file)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--form', type=Path, default=os.environ.get(
        'FORM', HERE.parents[2] / 'form-lang' / 'form'))
    parser.add_argument('--check', action='store_true', help='Only check Form and its flow plan')
    parser.add_argument('--measure', action='store_true', help='Include alternating session measurements')
    args = parser.parse_args()
    if args.measure and args.check:
        parser.error('--measure requires hosted tests')
    form = args.form.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='jr-form-', dir=os.getenv('JCODE_SCRATCH_DIR')) as tmp:
        work = Path(tmp).resolve()
        root = work / 'pilot'
        root.mkdir()
        checked(form, work, root / 'asm')
        if args.check:
            return
        package(root)
        cmd = ['justrust', 'test', '--remote', '--release', '--locked', '--lib', '--',
               '--test-threads=1', '--nocapture']
        if args.measure:
            cmd.append('--include-ignored')
        raise SystemExit(subprocess.run(cmd, cwd=root).returncode)


if __name__ == '__main__':
    main()
