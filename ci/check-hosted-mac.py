#!/usr/bin/env python3
"""Manual stable CI: production Mac client -> hosted Linux -> same Apple Silicon Mac."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import subprocess
import sys

CI = Path(__file__).resolve().parent
# Pin the exact first-party preview, never auto-approve an arbitrary checkout.
APPROVED = 'de056561833769a52b43024e3a5eb9892e710007c4ed98d854bdb5433d93e834'


def helper(name):
    spec = importlib.util.spec_from_file_location(name, CI.parent / 'scripts' / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


probe = helper('verify-hosted-mac')


def fixture_workspace(temp, create):
    # The hosted mirror uses the checkout basename. Keep this run's random
    # checkout as the only child of a private runner-local directory.
    parent = temp / 'mac-fixture'
    if create:
        parent.mkdir(mode=0o700)
        (parent / f'mac-{secrets.token_hex(12)}').mkdir()
    roots = list(parent.iterdir())
    probe.require(len(roots) == 1 and re.fullmatch(r'mac-[0-9a-f]{24}', roots[0].name)
                  and roots[0].is_dir() and roots[0].resolve() == roots[0], 'Unexpected fixture workspace')
    return roots[0]


def fixture(root):
    # darwin-smoke's build.rs asserts Linux and its main exercises the frameworks.
    # A second package makes selecting just the release tool distinguishable.
    (root / 'tool/src').mkdir(parents=True)
    (root / 'src').mkdir()
    for name in ('Cargo.toml', 'Cargo.lock', 'build.rs', 'answer.c', 'foundation.m', 'src/main.rs'):
        shutil.copyfile(CI / 'darwin-smoke' / name, root / name)
    manifest = root / 'Cargo.toml'
    manifest.write_text(manifest.read_text().replace('[features]', '[features]\ndefault = ["headers", "objc"]')
                        + 'members = ["tool"]\ndefault-members = [".", "tool"]\n')
    (root / 'tool/Cargo.toml').write_text(
        '[package]\nname = "release-tool"\nversion = "0.1.0"\nedition = "2021"\n')
    (root / 'tool/src/main.rs').write_text(
        'fn main() { println!("release-tool {}", std::env::consts::ARCH); }\n')
    (root / 'tool/build.rs').write_text('fn main() { assert!(cfg!(target_os = "linux")); }\n')
    # Cargo serializes even an otherwise locked graph in package name order.
    lock = root / 'Cargo.lock'
    shlex = '[[package]]\nname = "shlex"'
    lock.write_text(lock.read_text().replace(
        shlex, '[[package]]\nname = "release-tool"\nversion = "0.1.0"\n\n' + shlex))
    subprocess.run(['git', 'init', '-q', '--template='], cwd=root, check=True)
    (root / '.git/info').mkdir(exist_ok=True)
    (root / '.git/info/exclude').write_text('/target/\n')
    subprocess.run(['git', 'add', '-f', '--all'], cwd=root, check=True)


def prepare():
    production = helper('production-dogfood')
    selection = json.loads(production.fetch(f'{production.ENDPOINT}?target={probe.TARGET}', 65536))
    info = production.release_info(selection['tag'], probe.TARGET)
    binary = production.verified_binary(info, probe.TARGET)
    cli.parent.mkdir(mode=0o700)
    cli.write_bytes(binary)
    cli.chmod(0o700)
    probe.require(probe.arm64_executable(cli), 'Expected an Apple Silicon client')
    production.validate_release(cli, info['version'])
    print('arm64 Mac client:', info['tag'], hashlib.sha256(binary).hexdigest(), flush=True)
    fixture(root)
    subprocess.run(verify, cwd=root, check=True)
    probe.require(probe.preview(root, cli, os.environ)[1] == APPROVED, 'Unexpected fixture digest')


def fixture_products(root, redirected):
    products = []
    for out, names in ((root / 'target', ('release-tool',)), (redirected, ('release-tool', 'darwin-smoke'))):
        folder = out / probe.TARGET / 'release'
        apps = [folder / name for name in names]
        probe.require(folder.is_dir() and folder.resolve() == folder and set(folder.iterdir()) == set(apps)
                      and all(probe.arm64_executable(app) for app in apps),
                      f'Expected exactly {len(apps)} fixture arm64 executable(s)')
        products.extend(apps)
    return products


def check_replay(result):
    if result.returncode:
        # Allowlisted milestones only. Never print paths, CLI output or exceptions.
        step = next((s for s in ('workspace', 'package')
                     if f'Verifying {s} release on hosted Linux...' in result.stdout), None)
        where = f' at {step}' if step else ''
        raise SystemExit(f'Owner verifier failed{where}{probe.os_error_hint(result.stdout)}')
    lines = [line for line in result.stdout.splitlines() if line.startswith('RESULT')]
    probe.require(len(lines) == 2, 'Expected two successful owner verifier results')
    ids = set()
    for line, (label, count) in zip(lines, (('package', 1), ('workspace', 2))):
        match = re.fullmatch(rf'RESULT {label}: ({probe.RUN_ID}) hosted exit 0, {count} fresh arm64 executable\(s\)',
                             line)
        probe.require(match and match[1] not in ids, f'Unexpected owner verifier {label} result')
        ids.add(match[1])
    print(*lines, sep='\n', flush=True)


def submit():
    probe.require(os.environ.get('JCODE_API_KEY'), 'CI hosted login required')
    probe.require(probe.preview(root, cli, os.environ)[1] == APPROVED, 'Unexpected fixture digest')
    subprocess.run([cli, 'remote', 'use', 'hosted', '--platform', 'linux'], cwd=root, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    # Both requests share the same checkout and client. The verifier checks the
    # individual run IDs, cwd, arguments, hosted exit status and fresh Mach-O files.
    with ThreadPoolExecutor(max_workers=2) as pool:
        package = pool.submit(probe.build, root, cli, os.environ, 'package',
                              ['-p', 'release-tool'], root / 'target')
        workspace = pool.submit(probe.build, root, cli, os.environ, 'workspace',
                                ['--target-dir', str(redirected)], redirected)
        package.result()
        workspace.result()
    fixture_products(root, redirected)
    check_replay(probe.invoke(root, [*verify, '--approve', APPROVED], os.environ))


def execute():
    # No secrets, account home or runner command files in the child environment.
    dest = temp / 'execute'
    dest.mkdir()
    env = {'PATH': '/usr/bin:/bin', 'HOME': str(dest)}
    for app in fixture_products(root, redirected):
        subprocess.run(['codesign', '--verify', '--strict', app], env=env, check=True)
        text = subprocess.check_output([app], cwd=dest, env=env, text=True)
        if app.name == 'release-tool':
            probe.require(text.strip() == 'release-tool aarch64', 'Bad tool output')
        else:
            probe.require((dest / 'ran').read_text() == 'aarch64', 'Bad framework result')
        print('Ran', app.relative_to(root), hashlib.sha256(app.read_bytes()).hexdigest())


if __name__ == '__main__':
    probe.require(os.getenv('GITHUB_ACTIONS') == 'true' and platform.system() == 'Darwin'
                  and platform.machine() == 'arm64', 'Expected a disposable Apple Silicon runner')
    step = sys.argv[1]
    if step != 'submit':
        probe.require('JCODE_API_KEY' not in os.environ, 'Unexpected hosted credentials')
    temp = Path(os.environ['RUNNER_TEMP']).resolve(strict=True)
    root = fixture_workspace(temp, step == 'prepare')
    redirected = root / 'target/release products'
    cli = temp / 'mac-client/justrust'
    verify = [sys.executable, '-I', probe.__file__, '--package', 'release-tool']
    os.environ['PATH'] = str(cli.parent) + os.pathsep + os.environ['PATH']
    os.environ['JUSTRUST_HOME'] = str(temp / 'jr')
    {'prepare': prepare, 'submit': submit, 'run': execute}[step]()
