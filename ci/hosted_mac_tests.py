"""Bind the fixture's returned test harnesses to one hosted run, then run without credentials."""
import hashlib
import json
import os
from pathlib import Path
import re


TESTS = {'darwin-smoke': 'darwin_c_archive', 'release-tool': 'release_arch'}
RECEIPT = 'hosted-mac-tests.json'


def _read(probe, path):
    probe.require(path.is_file() and path.resolve() == path and path.stat().st_nlink == 1,
                  'Missing or linked Mac test metadata')
    try:
        return json.loads(path.read_bytes())
    except ValueError:
        raise SystemExit('Invalid Mac test metadata') from None


def _digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _snapshot(probe, root, home, run):
    probe.require(isinstance(run, str) and re.fullmatch(probe.RUN_ID, run), 'Invalid Mac test run')
    manifest = home / 'runs' / run / 'selected-artifacts.json'
    artifacts = _read(probe, manifest)
    probe.require(isinstance(artifacts, list) and len(artifacts) == len(TESTS), 'Expected two test artifacts')
    debug = root / 'target' / probe.TARGET / 'debug'
    products = {}
    for item in artifacts:
        probe.require(isinstance(item, dict) and item.get('reason') == 'compiler-artifact'
                      and isinstance(item.get('profile'), dict) and item['profile'].get('test') is True
                      and isinstance(item.get('target'), dict), 'Expected a compiler test artifact')
        target = item['target']
        name = target.get('name')
        probe.require(isinstance(name, str) and name in TESTS and name not in products
                      and target.get('test') is True and target.get('kind') == target.get('crate_types') == ['bin']
                      and str(item.get('package_id')).endswith(f'#{name}@0.1.0'), 'Unexpected test binary target')
        value = item.get('executable')
        probe.require(isinstance(value, str) and item.get('filenames') == [value], 'Unexpected test filenames')
        app = Path(value)
        # Upstream Cargo uses deps, JustRust's Cargo uses a per-package output directory.
        tag = app.name.rpartition('-')[2]
        filename = f"{name.replace('-', '_')}-{tag}"
        paths = (debug / 'deps' / filename, debug / 'build' / name / tag / 'out' / filename)
        probe.require(re.fullmatch('[0-9a-f]{16}', tag) and str(app) == value and app in paths
                      and app.resolve() == app and probe.arm64_executable(app) and app.stat().st_nlink == 1,
                      f'Expected a published arm64 harness for {name}')
        products[name] = app
    files = {p for p in debug.rglob('*') if p.is_symlink() or not p.is_dir()}
    probe.require(files == set(products.values()), 'Unexpected additional Mac test output')
    receipt = {'run': run, 'manifest': _digest(manifest),
               'products': {name: _digest(app) for name, app in products.items()}}
    return manifest, products, receipt


def collect(probe, root, home, run, result):
    """After hosted_receipt and a build into an unused debug directory, record only, never execute."""
    manifest, products, receipt = _snapshot(probe, root, home, run)
    lines = result.stdout.splitlines()
    reports = [line for line in lines if '; selected manifest ' in line]
    paths = [line for line in lines if line.startswith('justrust test executable:')]
    probe.require(result.returncode == 0 and len(reports) == 1 and reports[0].startswith('justrust remote: ')
                  and reports[0].endswith(f'; selected manifest {manifest}')
                  and sorted(paths) == sorted(f'justrust test executable: {app}' for app in products.values()),
                  'Reported Mac tests do not match the selected manifest')
    with (home / RECEIPT).open('x') as out:
        json.dump(receipt, out)


def execute(probe, root, home, dest, env):
    """Revalidate the full selection before launching either binary in the uncredentialed step."""
    probe.require('JCODE_API_KEY' not in os.environ and env == {'PATH': '/usr/bin:/bin', 'HOME': str(dest)},
                  'Expected an uncredentialed Mac test environment')
    saved = _read(probe, home / RECEIPT)
    probe.require(isinstance(saved, dict), 'Invalid Mac test receipt')
    _, products, current = _snapshot(probe, root, home, saved.get('run'))
    probe.require(saved == current, 'Returned Mac tests changed after collection')
    for name, test in TESTS.items():
        app = products[name]
        digest = saved['products'][name]
        signature = probe.invoke(dest, ['codesign', '--verify', '--strict', app], env)
        probe.require(not signature.returncode and _digest(app) == digest, f'Invalid signed harness for {name}')
        result = probe.invoke(dest, [app, '--exact', test, '--color', 'never'], env)
        lines = [line for line in result.stdout.splitlines() if line]
        probe.require(not result.returncode and len(lines) == 3 and lines[:2] == ['running 1 test', f'test {test} ... ok']
                      and lines[2].startswith('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;'),
                      f'Expected exactly one passing test: {test}')
        print(f'Ran {name}: {test} ... ok {digest}', flush=True)
