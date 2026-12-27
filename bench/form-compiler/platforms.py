#!/usr/bin/env python3
"""Reproduce and test one closed Form image pair. No arbitrary input or JIT on targets."""
import argparse
from hashlib import sha256
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile

if __package__:
    from .artifacts import TARGETS, verify
    from .run import HERE, checked, package
else:
    from artifacts import TARGETS, verify
    from run import HERE, checked, package

# This fixture has no external references. Nothing from a compiler log can be
# executed unless its entire image matches the reviewed bytes for that ISA.
IMAGES = {
    'x86_64': (32, 'bf487c42b482b5efe126d5f32615efab8d40f204ee2b99623408e4f13ce1f839'),
    'aarch64': (64, '65cc852539a36269d1ccae86cf6289be7a1a95ef4294aa90041588ea292ebbcb'),
}
LINUX_ARM = 'aarch64-unknown-linux-gnu'
SLOTS = 22


def validate(arch, data):
    width, digest = IMAGES[arch]
    if len(data) != width * SLOTS or sha256(data).hexdigest() != digest:
        raise ValueError(f'{arch}: unreviewed Form image')


def records(output):
    chunks = {arch: [] for arch in IMAGES}
    for line in output.splitlines():
        if not line.startswith('form-slot'):
            continue
        match = re.fullmatch(r'form-slot (x86_64|aarch64) ([0-9]+) ([0-9a-f]+)', line)
        if not match:
            raise ValueError('malformed Form record')
        arch, index, data = match.groups()
        if index != str(len(chunks[arch])) or len(data) != 2 * IMAGES[arch][0]:
            raise ValueError(f'{arch}: wrong slot order or length')
        chunks[arch].append(bytes.fromhex(data))
    images = {arch: b''.join(parts) for arch, parts in chunks.items()}
    for arch, data in images.items():
        validate(arch, data)
    return images


def prepare_host(root, form):
    root.mkdir()
    checked(form.resolve(strict=True), root.parent, root / 'asm')
    package(root)
    shutil.copyfile(HERE / 'export.rs', root / 'export.rs')
    shutil.copyfile(HERE / 'targets/src/corpus.rs', root / 'corpus.rs')
    with (root / 'host.rs').open('a') as host:
        host.write('\nmod export;\n')


def prepare_target(root, target, data):
    if target not in TARGETS:
        raise ValueError(f'unsupported target: {target}')
    arch = target.split('-')[0]
    validate(arch, data)
    # Keep generated assembly out of the checkout and out of all other builds.
    root.mkdir()
    for name in ['Cargo.toml', 'Cargo.lock', 'build.rs', 'src/main.rs', 'src/corpus.rs']:
        (root / name).parent.mkdir(exist_ok=True)
        shutil.copyfile(HERE / 'targets' / name, root / name)
    directive, unit = ('.byte', 1) if arch == 'x86_64' else ('.inst', 4)
    (root / 'images').mkdir()
    with (root / 'images' / f'{arch}.s').open('w') as out:
        for i in range(0, len(data), unit):
            word = int.from_bytes(data[i:i + unit], 'little')
            print(f'{directive} {word:#x}', file=out)


def linked(root, target, data):
    exe = root / 'target' / target / 'release' / 'form-abi'
    verify(exe, target, data)
    print(f'LINKED {target} sha256={sha256(exe.read_bytes()).hexdigest()}', flush=True)
    return exe


def check_results(target, output):
    lines = [line for line in output.splitlines() if line.startswith('form-abi ')]
    if lines != [f'form-abi {target} 90464 comparisons passed']:
        raise ValueError(f'{target}: missing, duplicate or wrong oracle result')


def native(root, target, data):
    """Run the verified artifact itself on a matching native CI runner."""
    exe = linked(root, target, data)
    os_name = 'Darwin' if target.endswith('-darwin') else 'Linux'
    arch = target.split('-')[0]
    if (platform.system(), platform.machine().replace('arm64', 'aarch64')) != (os_name, arch):
        raise ValueError('native runner OS or CPU mismatch')
    if os_name == 'Darwin':
        translated = subprocess.check_output(
            ['/usr/sbin/sysctl', '-in', 'sysctl.proc_translated'], text=True).strip()
        if translated not in ('', '0'):
            raise ValueError('translated macOS process is not native evidence')
    output = subprocess.check_output([exe.resolve()], text=True)
    check_results(target, output)
    print('NATIVE', platform.platform(), output.strip())


def capture(cmd, root, env=None):
    result = subprocess.run(cmd, cwd=root, env=env, stdout=subprocess.PIPE, text=True)
    print(result.stdout, end='', flush=True)
    result.check_returncode()
    return result.stdout


def hosted(args):
    with tempfile.TemporaryDirectory(prefix='jr-platforms-', dir=os.getenv('JCODE_SCRATCH_DIR')) as tmp:
        work = Path(tmp).resolve()
        host = work / 'host'
        prepare_host(host, args.form)
        flags = ['--remote', '--release', '--locked']
        images = records(capture(['justrust', 'test', *flags, '--lib', '--', '--test-threads=1',
                                  '--nocapture'], host))
        for target in dict.fromkeys(args.target or TARGETS):
            root = work / target
            data = images[target.split('-')[0]]
            prepare_target(root, target, data)
            options = [*flags, '--target', target]
            env = os.environ.copy()
            if target == LINUX_ARM:
                # Hosted Linux's cross-tool policy requires target-only emulated
                # TLS and a matching rebuilt std. Not a native ARM requirement.
                env['CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS'] = '-Ztls-model=emulated'
                options.append('-Zbuild-std=std,panic_abort')
            subprocess.run(['justrust', 'build', *options], cwd=root, env=env, check=True)
            linked(root, target, data)
            if target in args.test:
                result = capture(['justrust', 'test', *options, '--', '--exact',
                                  'compare_all_slots', '--nocapture'], root, env)
                check_results(target, result)
                print(f'TESTED {target} (separate hosted test harness)', flush=True)
            else:
                print(f'NOT RUN {target}', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='action', required=True)
    default_form = os.environ.get('FORM', HERE.parents[2] / 'form-lang' / 'form')
    verify_hosted = commands.add_parser('hosted', help='Generate both images and check hosted links')
    verify_hosted.add_argument('--form', type=Path, default=default_form)
    verify_hosted.add_argument('--target', action='append', choices=TARGETS, help='default: all four')
    verify_hosted.add_argument('--test', action='append', choices=TARGETS, default=[],
                               help='also require hosted test execution for this target')
    create = commands.add_parser('host', help='stage compiler crate on Linux x86-64')
    create.add_argument('root', type=Path)
    create.add_argument('--form', type=Path, default=default_form)
    for key in ['stage', 'native']:
        sub = commands.add_parser(key, help='stage native crate' if key == 'stage' else 'check and run linked binary')
        sub.add_argument('root', type=Path)
        sub.add_argument('target', choices=TARGETS)
        sub.add_argument('records', type=Path, help='unfiltered host test stdout')
    args = parser.parse_args()
    if args.action == 'hosted':
        if args.target and not set(args.test).issubset(args.target):
            parser.error('each --test must be a selected target')
        hosted(args)
    elif args.action == 'host':
        prepare_host(args.root.resolve(), args.form)
    else:
        image = records(args.records.read_text())[args.target.split('-')[0]]
        (native if args.action == 'native' else prepare_target)(args.root, args.target, image)


if __name__ == '__main__':
    main()
