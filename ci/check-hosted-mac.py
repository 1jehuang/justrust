#!/usr/bin/env python3
"""Manual stable CI: production Mac client -> hosted Linux -> same Apple Silicon Mac."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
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
from threading import Thread

CI = Path(__file__).resolve().parent
# Pin the exact first-party preview, never auto-approve an arbitrary checkout.
APPROVED = 'de056561833769a52b43024e3a5eb9892e710007c4ed98d854bdb5433d93e834'
SDK_APPROVED = '53f562f2dab14104288ba9bdafaa088027c77723c97b56c4d7710112278a1459'


def helper(name):
    spec = importlib.util.spec_from_file_location(name, CI.parent / 'scripts' / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


probe = helper('verify-hosted-mac')
RETRY = ['--target', probe.TARGET, '--release']
ADVICE = 'justrust build --remote --host-platform linux ' + ' '.join(RETRY)
DENIED = ('Native macOS hosted builds are not enabled for this account. '
          f'To cross-compile for Apple Silicon (v0.1.121+): `{ADVICE}`.')


def fixture_workspace(temp, create, name='mac-fixture'):
    # The hosted mirror uses the checkout basename. Keep this run's random
    # checkout as the only child of a private runner-local directory.
    parent = temp / name
    if create:
        parent.mkdir(mode=0o700)
        (parent / f'mac-{secrets.token_hex(12)}').mkdir()
    roots = list(parent.iterdir())
    probe.require(len(roots) == 1 and re.fullmatch(r'mac-[0-9a-f]{24}', roots[0].name)
                  and roots[0].is_dir() and roots[0].resolve() == roots[0], 'Unexpected fixture workspace')
    return roots[0]


def fixture(root, *, sdk_only=False):
    # darwin-smoke's build.rs asserts Linux and its main exercises the frameworks.
    (root / 'src').mkdir()
    for name in ('Cargo.toml', 'Cargo.lock', 'build.rs', 'answer.c', 'foundation.m'):
        shutil.copyfile(CI / 'darwin-smoke' / name, root / name)
    source = 'coremedia.rs' if sdk_only else 'src/main.rs'
    shutil.copyfile(CI / 'darwin-smoke' / source, root / 'src/main.rs')
    if not sdk_only:
        add_release_tool(root)
    subprocess.run(['git', 'init', '-q', '--template='], cwd=root, check=True)
    (root / '.git/info').mkdir(exist_ok=True)
    (root / '.git/info/exclude').write_text('/target/\n')
    subprocess.run(['git', 'add', '-f', '--all'], cwd=root, check=True)


def add_release_tool(root):
    # A second package makes selecting just the release tool distinguishable.
    (root / 'tool/src').mkdir(parents=True)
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


def simulate_denial(work, client, home):
    # The CI login may itself have native access. Reproduce the public 403
    # contract offline, before the step with the production login even starts.
    probe.require('JCODE_API_KEY' not in os.environ, 'Unexpected hosted credentials')
    seen = []

    class Admission(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            seen.append(self.path)
            if self.path not in ('/v1/me', '/v1/build/host'):
                return self.send_error(404)
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            self.wfile.write(b'{"builds":{"can_build":true,"included":10},"state":"absent"}')

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            seen.append((self.path, body.get('platform'), body.get('cmd')))
            self.send_response(403)
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            self.wfile.write(json.dumps({'error': {'code': 'macos_not_enabled', 'message': DENIED}}).encode())

    with HTTPServer(('127.0.0.1', 0), Admission) as server:
        base = f'http://127.0.0.1:{server.server_port}/v1'
        env = dict(os.environ, JCODE_HOME=str(home / 'fixture'), JCODE_API_KEY='offline-fixture', JCODE_API_BASE=base,
                   JUSTRUST_BUILD_BASE=base, JUSTRUST_HOME=str(home), JUSTRUST_NO_UPDATE='1',
                   JUSTRUST_NO_TELEMETRY='1', NO_PROXY='127.0.0.1', no_proxy='127.0.0.1')
        env.pop('JUSTRUST_HOST_PLATFORM', None)
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for args in (['remote', 'use', 'hosted', '--platform', 'macos'],
                         ['setup', 'set', 'host-platform', 'macos']):
                probe.require(not probe.invoke(work, [client, *args], env).returncode, 'Cannot set Mac defaults')
            probe.require(all(path in ('/v1/me', '/v1/build/host') for path in seen), 'Unexpected setup call')
            seen.clear()
            result = probe.invoke(work, [client, 'build', '--remote', *RETRY], env)
        finally:
            server.shutdown()
            thread.join()
    probe.require(seen == [('/v1/build/runs', 'macos', 'build ' + ' '.join(RETRY))]
                  and result.returncode != 0 and '403 (macos_not_enabled)' in result.stdout
                  and f'`{ADVICE}`' in result.stdout and not (work / 'target').exists(),
                  'Expected one native Mac refusal, intact advice and no fallback')
    print('Simulated native Mac 403: one admission, no build. Testing:', ADVICE, flush=True)


def check_mac_defaults(home):
    probe.require(json.loads((home / 'remote/hosted-platform.json').read_text()) == 'macos'
                  and json.loads((home / 'platform/config.json').read_text())['values']['host-platform'] == 'macos',
                  'Expected the original Mac preferences to remain set')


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
    paths, digest = probe.preview(root, cli, os.environ)
    probe.require(digest == APPROVED, 'Unexpected fixture digest')
    # Don't warm the concurrent-release checkout or reuse products from it.
    probe.stage(root, recovery, paths, digest, cli, os.environ)
    simulate_denial(recovery, cli, home)
    check_mac_defaults(home)
    fixture(sdk, sdk_only=True)
    probe.require(probe.preview(sdk, cli, os.environ)[1] == SDK_APPROVED, 'Unexpected SDK fixture digest')


def fixture_products(root, redirected=None):
    products = []
    both = ('release-tool', 'darwin-smoke')
    outputs = [(root / 'target', both)] if redirected is None else [
        (root / 'target', ('release-tool',)), (redirected, both)]
    for out, names in outputs:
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


def sdk_build(work, client, home, out):
    # This import isn't in the Linux framework stubs. Require actual SDK
    # finishing on the client Mac, not a full native build or a hosted Mac.
    env = dict(os.environ, JUSTRUST_HOST_PLATFORM='linux')
    probe.require(not os.path.lexists(out), 'Previous SDK output exists')
    probe.require(probe.preview(work, client, env)[1] == SDK_APPROVED, 'Unexpected SDK fixture digest')
    result = probe.invoke(work, [client, 'macos-link', 'build', '--mac', 'local', '--target', probe.TARGET,
                                '--bin', 'darwin-smoke', '--locked', '--out', str(out)], env)
    run, args = probe.hosted_receipt(work, client, env, 'sdk', result)
    probe.require(args[:4] == ['rustc', f'--target={probe.TARGET}', '--bin=darwin-smoke', '--locked']
                  and args[-1] == f'-Clink-arg=--jr-linux-first={run}'
                  and 'sending only the final SDK link package' in result.stdout,
                  'Expected a Linux-first SDK handoff')
    package = home / 'runs' / run / 'macos.jrlink'
    info = probe.invoke(work, [client, 'macos-link', 'inspect', package], env)
    probe.require(not info.returncode and f'(run {run}), not linked' in info.stdout
                  and 'framework: CoreMedia' in info.stdout.splitlines(), 'Unexpected SDK package')
    probe.require(probe.arm64_executable(out) and out.resolve() == out
                  and f'{hashlib.sha256(out.read_bytes()).hexdigest()}  {out}' in result.stdout.splitlines(),
                  'SDK output does not match the reported executable')
    print(f'RESULT sdk: {run} hosted exit 0, CoreMedia linked on client Mac', flush=True)


def submit():
    probe.require(os.environ.get('JCODE_API_KEY'), 'CI hosted login required')
    for work in (root, recovery):
        probe.require(probe.preview(work, cli, os.environ)[1] == APPROVED, 'Unexpected fixture digest')
    check_mac_defaults(home)
    # Same client, project and preferences as the denial. Never run a command
    # parsed from an error. Use the reviewed arguments against production.
    probe.build(recovery, cli, dict(os.environ, JUSTRUST_HOST_PLATFORM='macos'),
                'recovery', [], recovery / 'target', flags=RETRY)
    fixture_products(recovery)
    check_mac_defaults(home)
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
    sdk_build(sdk, cli, home, sdk_app)
    check_mac_defaults(home)


def execute():
    # No secrets, account home or runner command files in the child environment.
    dest = temp / 'execute'
    dest.mkdir()
    env = {'PATH': '/usr/bin:/bin', 'HOME': str(dest)}
    probe.require(probe.arm64_executable(sdk_app), 'Missing SDK executable')
    imports = subprocess.check_output(['otool', '-L', sdk_app], env=env, text=True)
    probe.require('/CoreMedia.framework/' in imports, 'Missing CoreMedia framework')
    for app in fixture_products(recovery) + fixture_products(root, redirected) + [sdk_app]:
        (dest / 'ran').unlink(missing_ok=True)
        subprocess.run(['codesign', '--verify', '--strict', app], env=env, check=True)
        text = subprocess.check_output([app], cwd=dest, env=env, text=True)
        if app == sdk_app:
            probe.require(text.strip() == 'CoreMedia SDK link succeeded', 'Bad CoreMedia result')
        elif app.name == 'release-tool':
            probe.require(text.strip() == 'release-tool aarch64', 'Bad tool output')
        else:
            probe.require((dest / 'ran').read_text() == 'aarch64', 'Bad framework result')
        print('Ran', app.relative_to(temp), hashlib.sha256(app.read_bytes()).hexdigest())


if __name__ == '__main__':
    probe.require(os.getenv('GITHUB_ACTIONS') == 'true' and platform.system() == 'Darwin'
                  and platform.machine() == 'arm64', 'Expected a disposable Apple Silicon runner')
    step = sys.argv[1]
    if step != 'submit':
        probe.require('JCODE_API_KEY' not in os.environ, 'Unexpected hosted credentials')
    temp = Path(os.environ['RUNNER_TEMP']).resolve(strict=True)
    root = fixture_workspace(temp, step == 'prepare')
    recovery = fixture_workspace(temp, step == 'prepare', 'mac-recovery')
    sdk = fixture_workspace(temp, step == 'prepare', 'mac-sdk')
    sdk_app = temp / 'coremedia-app'
    redirected = root / 'target/release products'
    cli = temp / 'mac-client/justrust'
    verify = [sys.executable, '-I', probe.__file__, '--package', 'release-tool']
    os.environ['PATH'] = str(cli.parent) + os.pathsep + os.environ['PATH']
    home = temp / 'jr'
    os.environ['JUSTRUST_HOME'] = str(home)
    {'prepare': prepare, 'submit': submit, 'run': execute}[step]()
