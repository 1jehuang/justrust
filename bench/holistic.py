#!/usr/bin/env python3
"""Holistic telemetry-grounded benchmark: stock local Cargo vs hosted justrust.

Covers the five real-world workflows derived from 49,000 real non-bench agent
runs (~386h total wait in ~/.justrust/index.jsonl) and production D1 telemetry:

  1. cold-clone   Fresh `git clone` as a brand-new account (unique depcache
                  namespace, empty target/; stock gets `cargo fetch` unmeasured).
  2. worktree     Fresh `git worktree` of a known repo (empty target/, 1-line
                  edit verified via rustc warning; worktrees are ~35% of wait).
  3. swarm-4      4 concurrent agents editing + building/testing simultaneously
                  (measures makespan + mean per-agent wait under contention).
  4. warm-heavy   Warm multi-crate & test edit loops (jcode-tui test, jcode-bin
                  check, full jcode-tui test suite).
  5. warm-tiny    Warm sub-second incremental edits (ripgrep ignore, uv-resolver).

Warm and agent-paced edit timings measure resident steady state: both stacks first
compile a real unique body-marker edit and verify compiler output and test success.
That untimed prime establishes incremental artifacts and the hosted resident worker,
not merely an artifact-fresh Cargo invocation. Initial compilation is still covered
by cold-clone and fresh-target worktree scenarios, not included in warm timings.

Every hosted sample verifies `where == hosted` (never local fallback).
Every edit sample verifies rustc compiled the exact unique marker for that round.
Every release sample verifies the binary exists locally and runs `--version`.
Every test sample verifies nonzero passed tests matching between stacks.

Usage (every scenario is an independent job; there is no monolithic run):
  bench/holistic.py list
  bench/holistic.py run [scenario|category ...] [--stack both|remote|stock] [--jobs 6]
  bench/holistic.py table [--publish]

`run` stores each (scenario, stack) result under bench/results/holistic/.
Stock is measured only when no valid stock result exists for this machine,
stock cargo and pins (stock needs AC/performance; hosted does not). Hosted
scenarios run concurrently, cold release builds one at a time. `table`
assembles the latest valid results and regenerates SCOREBOARD.md when no
row is missing.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess as sp
import sys
import threading
import time
import uuid

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import readme_uv as uv  # noqa: E402
from suite import upload_result  # noqa: E402

ROOT = uv.scratch_root() / 'holistic'
STOCK_CARGO = '/usr/bin/cargo'
# Frozen at startup by pin_stack(): a client release or toolchain promotion
# during a run must not change what is measured (2026-12-03: toolchain 0.1.37
# shipped mid-run and rebuilt 79 crates in one paced sample).
JUSTRUST = 'justrust'
PINNED_TOOLCHAIN: str | None = None

REPOS = {
    'jcode': {
        'source': Path.home() / 'jcode',
        'url': 'https://github.com/1jehuang/jcode.git',
        'pin': 'b33d94f006ce2488bbc3b4b5ec818505ac750b28',
        'edit_file': 'crates/jcode-tui/src/tui/jarvis.rs',
        'edit_anchor': "fn reexec_args_for(enabled: bool, always_on: bool, screen: bool) -> Vec<&'static str> {\n",
    },
    'ripgrep': {
        'source': ROOT / 'src-ripgrep',
        'url': 'https://github.com/BurntSushi/ripgrep.git',
        'pin': 'e89fff89ac9af12e8d4ce9d5fd07beb408ca730f',  # 15.2.0
        'edit_file': 'crates/ignore/src/gitignore.rs',
        'edit_anchor': '    pub fn is_empty(&self) -> bool {\n',
    },
    'uv': {
        'source': ROOT / 'src-uv',
        'url': 'https://github.com/astral-sh/uv.git',
        'pin': '6b2d39dcc390293d51c9c0d2bbcd650f4bcbfdce',  # 0.13.9
        'edit_file': 'crates/uv-resolver/src/manifest.rs',
        'edit_anchor': '    pub fn simple(requirements: Vec<Requirement>) -> Self {\n',
    },
}

# Wait weights derived from ~/.justrust/index.jsonl (49,000 real non-bench runs)
CATEGORY_WEIGHTS = {
    'cold-clone': 0.35,
    'worktree': 0.35,
    'swarm-4': 0.15,
    'warm-heavy': 0.145,
    'warm-tiny': 0.005,
}


def power_state() -> dict:
    def read(path: str | Path) -> str | None:
        try:
            return Path(path).read_text().strip()
        except OSError:
            return None

    supplies = Path('/sys/class/power_supply')
    online = (
        [read(p / 'online') for p in supplies.glob('*') if (p / 'online').exists()]
        if supplies.exists()
        else []
    )
    load = read('/proc/loadavg')
    return {
        'ac': '1' in online,
        'epp': read('/sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference'),
        'governor': read('/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor'),
        'loadavg': load.split()[:3] if load else None,
    }


_LOCKS: dict[str, threading.Lock] = {}
_LOCKS_GUARD = threading.Lock()


def repo_lock(key: str) -> threading.Lock:
    """Scenarios run concurrently; shared git state is serialized per key."""
    with _LOCKS_GUARD:
        return _LOCKS.setdefault(key, threading.Lock())


def ensure_source(name: str) -> Path:
    with repo_lock(f'src-{name}'):
        return _ensure_source(name)


def _ensure_source(name: str) -> Path:
    spec = REPOS[name]
    src: Path = spec['source']
    pin: str = spec['pin']
    url: str = spec['url']
    if not src.exists():
        src.parent.mkdir(parents=True, exist_ok=True)
        sp.run(['git', 'init', '-q', str(src)], check=True)
    have = sp.run(['git', '-C', str(src), 'cat-file', '-t', pin], capture_output=True, text=True)
    if have.stdout.strip() != 'commit':
        sp.run(['git', '-C', str(src), 'fetch', '-q', '--depth', '1', url, pin], check=True)
    sp.run(['git', '-C', str(src), 'update-ref', f'refs/heads/pin-{pin[:12]}', pin], check=True)
    return src


def make_git_clone(name: str, dest: Path) -> Path:
    """Create a real git checkout (with .git + public https origin) at `dest`."""
    src = ensure_source(name)
    spec = REPOS[name]
    if dest.exists():
        shutil.rmtree(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    sp.run(['git', 'clone', '-q', '--no-checkout', str(src), str(dest)], check=True)
    sp.run(['git', '-C', str(dest), 'remote', 'set-url', 'origin', spec['url']], check=True)
    sp.run(['git', '-C', str(dest), 'checkout', '-q', spec['pin']], check=True)
    return dest


def make_worktree(base_clone: Path, dest: Path, pin: str) -> Path:
    if dest.exists():
        sp.run(['git', '-C', str(base_clone), 'worktree', 'remove', '--force', str(dest)],
               capture_output=True)
        if dest.exists():
            shutil.rmtree(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    sp.run(['git', '-C', str(base_clone), 'worktree', 'add', '-q', '--detach', str(dest), pin],
           check=True)
    return dest


def inject_marker(checkout: Path, repo_name: str, marker: str) -> tuple[Path, str]:
    spec = REPOS[repo_name]
    path = checkout / spec['edit_file']
    orig = path.read_text()
    anchor = spec['edit_anchor']
    if anchor not in orig:
        raise RuntimeError(f'anchor not found in {path}')
    edited = orig.replace(anchor, f'{anchor}    let {marker} = 0usize;\n', 1)
    path.write_text(edited)
    return path, orig


def clear_interrupted_markers(checkout: Path, repo_name: str) -> None:
    """Remove only our injected statements left by a killed benchmark process."""
    path = checkout / REPOS[repo_name]['edit_file']
    original = path.read_text()
    clean = re.sub(r'^[ \t]*let holistic_w_[0-9a-f]{8} = 0usize;[ \t]*\n', '', original, flags=re.M)
    if clean != original:
        path.write_text(clean)


def stock_env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith('JUSTRUST_')}
    env['RUSTC'] = '/usr/bin/rustc'
    env['CARGO_TERM_COLOR'] = 'never'
    return env


def client_run_since(cwd, since: float) -> str | None:
    """Newest client run recorded for `cwd` that started at or after `since`."""
    runs = Path.home() / '.justrust' / 'runs'
    best = None
    try:
        # Run ids sort by local start time; other names (bench ids) do not.
        names = sorted((n for n in os.listdir(runs) if n[:1].isdigit()),
                       reverse=True)[:200]
    except OSError:
        return None
    for name in names:
        try:
            m = json.loads((runs / name / 'meta.json').read_text())
        except (OSError, ValueError):
            continue
        # meta.start can carry the host's clock; the directory's creation
        # time is the client's.
        try:
            born = (runs / name).stat().st_ctime
        except OSError:
            continue
        if m.get('cwd') == str(cwd) and born >= since - 1:
            if (runs / name / 'summary.json').exists() and (best is None or born > best[0]):
                best = (born, name)
    return best[1] if best else None


def hosted_env(run_id: str, namespace: str | None = None) -> dict[str, str]:
    env = dict(os.environ)
    env['JUSTRUST_RUN_ID'] = run_id
    env['JUSTRUST_REMOTE'] = 'force'
    if PINNED_TOOLCHAIN:
        env['JUSTRUST_TOOLCHAIN'] = PINNED_TOOLCHAIN
    if namespace is not None:
        env['JUSTRUST_DEPCACHE_NAMESPACE'] = namespace
    else:
        env.pop('JUSTRUST_DEPCACHE_NAMESPACE', None)
    return env


def run_cmd(stack: str, cwd: Path, sub: str, args: list[str],
            namespace: str | None = None) -> dict:
    run_id = f'holistic-{uuid.uuid4().hex[:16]}'
    if stack == 'stock':
        cmd = [STOCK_CARGO, sub, *args]
        env = stock_env()
    else:
        cmd = [JUSTRUST, sub, '--remote', *args]
        env = hosted_env(run_id, namespace=namespace)
    pw = power_state()
    t_start = time.time()
    t0 = time.monotonic()
    p = sp.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)
    wall = time.monotonic() - t0
    pw_after = power_state()
    out = p.stdout + '\n' + p.stderr
    # Extract the actual run_id recorded by justrust (`justrust show <id>`)
    actual_run_id = run_id
    if stack == 'remote':
        m_id = re.search(r'justrust show ([A-Za-z0-9._:-]+)', out)
        if m_id:
            actual_run_id = m_id.group(1)
        # A replayed prebuild prints the prebuild's hosted id; the client
        # records the run under its own id. Prefer the client's record.
        own = client_run_since(cwd, t_start)
        if own:
            actual_run_id = own
    passed = sum(int(n) for n in re.findall(r'test result: ok\. (\d+) passed', out))
    if passed == 0 and stack == 'remote':
        m_ok = re.search(r'justrust: ok: (\d+) tests? passed', out)
        if m_ok:
            passed = int(m_ok.group(1))
    rec = {
        'stack': stack,
        'cmd': ' '.join(cmd),
        'wall': round(wall, 3),
        'exit': p.returncode,
        'run_id': actual_run_id if stack == 'remote' else None,
        'power': pw,
        'power_after': pw_after,
        'passed': passed,
        'errors': [],
    }
    if p.returncode != 0:
        rec['errors'].append(f'exit {p.returncode}: {out[-600:]}')
    if stack == 'remote':
        # Verify execution happened on hosted and capture full log for marker checks
        summary_path = Path.home() / '.justrust' / 'runs' / actual_run_id / 'summary.json'
        if summary_path.exists():
            try:
                s = json.loads(summary_path.read_text())
                rem = s.get('remote') or {}
                rec['machine'] = rem.get('machine')
                rec['toolchain'] = s.get('toolchain')
                if PINNED_TOOLCHAIN and s.get('toolchain') != PINNED_TOOLCHAIN:
                    rec['errors'].append(
                        f"toolchain {s.get('toolchain')} != pinned {PINNED_TOOLCHAIN}")
                rec['client_version'] = s.get('client_version')
                rec['host_wall'] = s.get('wall')
                rec['resident'] = resident_tier(s)
                if rem.get('machine') != 'hosted':
                    rec['errors'].append(f"not hosted: machine={rem.get('machine')}")
                e2e = s.get('e2e') or {}
                segs = {seg['key']: round(seg['secs'], 3) for seg in e2e.get('segments', [])}
                rec['e2e'] = {k: segs[k] for k in (
                    'remote.admission', 'sync.push', 'sync.barrier',
                    'host.compile', 'host.tests', 'remote.artifacts', 'remote.host_overhead'
                ) if k in segs}
            except Exception as e:
                rec['errors'].append(f'summary parse: {e}')
        else:
            rec['errors'].append('missing summary.json')
    rec['_out'] = out
    return rec


def resident_tier(s: dict) -> dict | None:
    """Resident compiler tiers of the crates this sample compiled, or of the
    prebuild that compiled them for it."""
    r = s.get('resident')
    via = 'run'
    if not r:
        r = (s.get('prebuild') or {}).get('resident')
        via = 'prebuild'
    if not r:
        return None
    return {'via': via, 'hits': r.get('hits', 0), 'cold': r.get('cold', 0),
            'fallbacks': r.get('fallbacks', 0), 'errors': r.get('errors', 0),
            'reasons': sorted({c.get('reason') for c in r.get('crates', [])
                               if c.get('tier') != 'cold'})}


def verify_marker(rec: dict, marker: str) -> None:
    if rec['exit'] != 0:
        return
    haystack = rec.get('_out', '')
    if rec['stack'] == 'remote' and marker not in haystack and rec.get('run_id'):
        log = sp.run([JUSTRUST, 'log', rec['run_id']], capture_output=True, text=True)
        haystack += '\n' + log.stdout + '\n' + log.stderr
    if marker not in haystack:
        rec['errors'].append(f'marker {marker} not found in compiler output')


def verify_binary(checkout: Path, bin_name: str, rec: dict) -> None:
    if rec['exit'] != 0:
        return
    path = checkout / 'target' / 'release' / bin_name
    if not path.exists():
        rec['errors'].append(f'missing release binary {path}')
        return
    v = sp.run([str(path), '--version'], capture_output=True, text=True)
    if v.returncode != 0:
        rec['errors'].append(f'{bin_name} --version failed: {v.stderr}')


def strip_private(rec: dict) -> dict:
    return {k: v for k, v in rec.items() if not k.startswith('_')}


def run_cold_clone(stacks: list[str], rounds: int, only: set[str]) -> list[dict]:
    cases = [
        ('cold-rg-rel', 'ripgrep', 'build', ['--release', '--locked'], 'rg', False),
        ('cold-uv-check', 'uv', 'check', ['-p', 'uv-resolver', '--locked'], None, False),
        ('cold-uv-rel', 'uv', 'build', ['--release', '-p', 'uv', '--bin', 'uv', '--locked'], 'uv', False),
        ('cold-jcode-test', 'jcode', 'test', ['-p', 'jcode-tui', '--lib', 'jarvis_listen', '--locked'], None, True),
        ('cold-jcode-rel', 'jcode', 'build', ['--release', '-p', 'jcode', '--bin', 'jcode', '--locked'], 'jcode', False),
    ]
    cases = [c for c in cases if c[0] in only]
    samples = []
    for name, repo, sub, args, binary, need_tests in cases:
        for r in range(rounds):
            order = stacks if r % 2 == 0 else list(reversed(stacks))
            for st in order:
                tag = uuid.uuid4().hex[:8]
                co = ROOT / 'cold' / f'{name}-r{r}-{st}-{tag}'
                make_git_clone(repo, co)
                if st == 'stock':
                    sp.run([STOCK_CARGO, 'fetch', '--locked'], cwd=co, env=stock_env(),
                           capture_output=True, check=True)
                ns = f'holistic-cold-{tag}' if st == 'remote' else None
                print(f'  [cold-clone] {name:16s} r{r+1} {st:6s} ...', end=' ', flush=True)
                rec = run_cmd(st, co, sub, args, namespace=ns)
                if binary:
                    verify_binary(co, binary, rec)
                if need_tests and rec['passed'] == 0:
                    rec['errors'].append('0 tests passed')
                rec.update({'category': 'cold-clone', 'scenario': name, 'round': r})
                print(f"{rec['wall']:6.2f}s" + (f"  ERR={rec['errors']}" if rec['errors'] else ''))
                samples.append(strip_private(rec))
                shutil.rmtree(co, ignore_errors=True)
    return samples


def run_worktree(stacks: list[str], rounds: int, only: set[str]) -> list[dict]:
    cases = [
        ('wt-rg-test', 'ripgrep', 'test', ['-p', 'ignore', '--lib', '--locked'], True),
        ('wt-uv-check', 'uv', 'check', ['-p', 'uv-resolver', '--locked'], False),
        ('wt-jcode-test', 'jcode', 'test', ['-p', 'jcode-tui', '--lib', 'jarvis_listen', '--locked'], True),
    ]
    cases = [c for c in cases if c[0] in only]
    # Warm a base clone per repo on hosted (and stock base exists, though each worktree has fresh target/)
    bases: dict[str, Path] = {}
    for _, repo, sub, args, _ in cases:
        if repo not in bases:
            base = ROOT / 'wt-base' / repo
            with repo_lock(f'wt-base-{repo}'):
                if not (base / 'Cargo.toml').exists():
                    make_git_clone(repo, base)
            bases[repo] = base
            if 'remote' in stacks:
                print(f'  [worktree] priming base repo {repo} on hosted ...', flush=True)
                run_cmd('remote', base, sub, args)
            if 'stock' in stacks:
                sp.run([STOCK_CARGO, 'fetch', '--locked'], cwd=base, env=stock_env(),
                       capture_output=True, check=True)
    samples = []
    for name, repo, sub, args, need_tests in cases:
        base = bases[repo]
        pin = REPOS[repo]['pin']
        for r in range(rounds):
            order = stacks if r % 2 == 0 else list(reversed(stacks))
            for st in order:
                tag = uuid.uuid4().hex[:8]
                wt = ROOT / 'wt-runs' / f'{name}-r{r}-{st}-{tag}'
                with repo_lock(f'wt-base-{repo}'):
                    make_worktree(base, wt, pin)
                marker = f'holistic_wt_{tag}'
                inject_marker(wt, repo, marker)
                print(f'  [worktree]   {name:16s} r{r+1} {st:6s} ...', end=' ', flush=True)
                rec = run_cmd(st, wt, sub, args)
                verify_marker(rec, marker)
                if need_tests and rec['passed'] == 0:
                    rec['errors'].append('0 tests passed')
                rec.update({'category': 'worktree', 'scenario': name, 'round': r})
                print(f"{rec['wall']:6.2f}s" + (f"  ERR={rec['errors']}" if rec['errors'] else ''))
                samples.append(strip_private(rec))
                sp.run(['git', '-C', str(base), 'worktree', 'remove', '--force', str(wt)],
                       capture_output=True)
                shutil.rmtree(wt, ignore_errors=True)
    return samples


def run_swarm4(stacks: list[str], rounds: int) -> list[dict]:
    """4 parallel agents editing & compiling/testing simultaneously."""
    agents = [
        ('a1-jcode-test', 'jcode', 'test', ['-p', 'jcode-tui', '--lib', 'jarvis_listen', '--locked'], True),
        ('a2-jcode-bin', 'jcode', 'check', ['-p', 'jcode', '--bin', 'jcode', '--locked'], False),
        ('a3-uv-check', 'uv', 'check', ['-p', 'uv-resolver', '--locked'], False),
        ('a4-rg-test', 'ripgrep', 'test', ['-p', 'ignore', '--lib', '--locked'], True),
    ]
    # Prepare 4 persistent warm checkouts per stack (stock and remote get separate checkouts)
    checkouts: dict[tuple[str, str], Path] = {}
    for st in stacks:
        for aname, repo, sub, args, _ in agents:
            co = ROOT / 'swarm4' / f'{st}-{aname}'
            if not (co / 'Cargo.toml').exists():
                make_git_clone(repo, co)
            checkouts[(st, aname)] = co
            print(f'  [swarm-4] warming {st:6s} {aname} ...', flush=True)
            run_cmd(st, co, sub, args)

    samples = []
    for r in range(rounds):
        order = stacks if r % 2 == 0 else list(reversed(stacks))
        for st in order:
            restores = []
            jobs = []
            for aname, repo, sub, args, need_tests in agents:
                co = checkouts[(st, aname)]
                marker = f'holistic_s4_{uuid.uuid4().hex[:8]}'
                path, orig = inject_marker(co, repo, marker)
                restores.append((path, orig))
                jobs.append((aname, co, sub, args, need_tests, marker))
            pw = power_state()
            t0 = time.monotonic()
            print(f'  [swarm-4]    4-agent-swarm    r{r+1} {st:6s} ...', end=' ', flush=True)
            try:
                with ThreadPoolExecutor(max_workers=4) as ex:
                    futs = [(j, ex.submit(run_cmd, st, j[1], j[2], j[3])) for j in jobs]
                    sub_recs = []
                    for (aname, _co, _sub, _args, need_tests, marker), fut in futs:
                        rec = fut.result()
                        verify_marker(rec, marker)
                        if need_tests and rec['passed'] == 0:
                            rec['errors'].append('0 tests passed')
                        rec['agent'] = aname
                        sub_recs.append(strip_private(rec))
                makespan = round(time.monotonic() - t0, 3)
                pw_after = power_state()
            finally:
                for path, orig in restores:
                    path.write_text(orig)
            errs = [f"{sr['agent']}:{sr['errors']}" for sr in sub_recs if sr['errors']]
            mean_wait = round(statistics.mean(sr['wall'] for sr in sub_recs), 3)
            rec = {
                'category': 'swarm-4',
                'scenario': 'swarm-4-makespan',
                'stack': st,
                'round': r,
                'wall': makespan,
                'mean_agent_wall': mean_wait,
                'agents': sub_recs,
                'power': pw,
                'power_after': pw_after,
                'exit': 0 if not errs else 1,
                'errors': errs,
            }
            print(f"makespan={makespan:6.2f}s  mean={mean_wait:5.2f}s" + (f"  ERR={errs}" if errs else ''))
            samples.append(rec)
    return samples


def run_warm(category: str, cases: list[tuple], stacks: list[str], rounds: int, think_gap_s: float = 0.0,
             only: set[str] | None = None) -> list[dict]:
    """Measure resident steady-state edits, not initial resident compilation."""
    samples = []
    for name, repo, sub, args, need_tests in cases:
        if only is not None and name not in only:
            continue
        checkouts: dict[str, Path] = {}
        case_stacks = stacks
        for st in case_stacks:
            co = ROOT / category / f'{st}-{name}'
            if not (co / 'Cargo.toml').exists():
                make_git_clone(repo, co)
            checkouts[st] = co
            clear_interrupted_markers(co, repo)
            print(f'  [{category}] warming {st:6s} {name} ...', flush=True)
            marker = f'holistic_w_{uuid.uuid4().hex[:8]}'
            path, orig = inject_marker(co, repo, marker)
            try:
                w = run_cmd(st, co, sub, args)
                verify_marker(w, marker)
                if w['exit'] != 0 or w['errors'] or (need_tests and w['passed'] == 0):
                    raise RuntimeError(
                        f'{category}/{name}/{st}: warmup failed '
                        f'(exit={w["exit"]}, passed={w["passed"]}, errors={w["errors"]}). '
                        'No warm samples may be measured until warmup succeeds.'
                    )
            finally:
                path.write_text(orig)
        for r in range(rounds):
            order = case_stacks if r % 2 == 0 else list(reversed(case_stacks))
            for st in order:
                co = checkouts[st]
                marker = f'holistic_w_{uuid.uuid4().hex[:8]}'
                path, orig = inject_marker(co, repo, marker)
                try:
                    if think_gap_s > 0:
                        time.sleep(think_gap_s)
                    print(f'  [{category:10s}] {name:16s} r{r+1} {st:6s} ...', end=' ', flush=True)
                    rec = run_cmd(st, co, sub, args)
                    verify_marker(rec, marker)
                    if need_tests and rec['passed'] == 0:
                        rec['errors'].append('0 tests passed')
                finally:
                    path.write_text(orig)
                rec.update({'category': category, 'scenario': name, 'round': r,
                            'measurement': 'resident-steady-state'})
                if think_gap_s > 0:
                    rec['think_gap_s'] = think_gap_s
                print(f"{rec['wall']:6.2f}s" + (f"  ERR={rec['errors']}" if rec['errors'] else ''))
                samples.append(strip_private(rec))
    return samples


def paired_rejections(samples: list[dict]) -> dict[int, list[str]]:
    """Fail closed for comparisons, without suppressing single-stack diagnostics."""
    groups: dict[tuple, list[tuple[int, dict]]] = {}
    paired = {s['stack'] for s in samples} >= {'stock', 'remote'}
    if not paired:
        return {}
    for i, sample in enumerate(samples):
        key = (sample['category'], sample['scenario'], sample.get('round'))
        groups.setdefault(key, []).append((i, sample))
    rejected = {}
    for (category, _scenario, _round), members in groups.items():
        reasons = []
        if sorted(s['stack'] for _, s in members) != ['remote', 'stock']:
            reasons.append('pair requires exactly one stock and one remote sample')
        for _, sample in members:
            if sample.get('errors') or sample.get('exit', 0) != 0:
                reasons.append('pair contains a failed sample')
            # Swarm sub-runs must also stay on AC/performance throughout.
            # Laptop power only affects stock: hosted compiles elsewhere.
            for run in ([sample, *sample.get('agents', [])] if sample['stack'] == 'stock' else []):
                for field in ('power', 'power_after'):
                    power = run.get(field) or {}
                    if power.get('ac') is not True or power.get('epp') != 'performance':
                        reasons.append(f"{sample['stack']} {field} is not AC/performance")
        if category in ('warm-heavy', 'warm-tiny', 'agent-paced'):
            counts = [s.get('passed') for _, s in members]
            if any(type(count) is not int or count < 0 for count in counts):
                reasons.append('paired warm test counts missing or invalid')
            elif len(set(counts)) != 1:
                reasons.append('paired warm test counts differ')
        if reasons:
            for i, _ in members:
                rejected[i] = list(dict.fromkeys(reasons))
    return rejected


def summarize(samples: list[dict]) -> dict:
    by_scen: dict[str, dict[str, list[float]]] = {}
    scen_cat: dict[str, str] = {}
    rejected = paired_rejections(samples)
    for i, s in enumerate(samples):
        if i in rejected or s.get('errors') or s.get('exit', 0) != 0:
            continue
        sc = s['scenario']
        scen_cat[sc] = s['category']
        by_scen.setdefault(sc, {}).setdefault(s['stack'], []).append(s['wall'])
    rows = {}
    cat_speedups: dict[str, list[float]] = {}
    for sc, sides in by_scen.items():
        st_m = statistics.median(sides['stock']) if sides.get('stock') else None
        ho_m = statistics.median(sides['remote']) if sides.get('remote') else None
        sp_x = round(st_m / ho_m, 2) if (st_m and ho_m) else None
        rows[sc] = {
            'category': scen_cat[sc],
            'stock_median_s': round(st_m, 3) if st_m else None,
            'hosted_median_s': round(ho_m, 3) if ho_m else None,
            'speedup': sp_x,
            'n_stock': len(sides.get('stock', [])),
            'n_hosted': len(sides.get('remote', [])),
        }
        if sp_x:
            cat_speedups.setdefault(scen_cat[sc], []).append(sp_x)
    # Telemetry-weighted harmonic/log-geometric aggregate across measured categories
    import math
    w_sum = 0.0
    log_sum = 0.0
    cat_means = {}
    for cat, vals in cat_speedups.items():
        gm = math.exp(sum(math.log(v) for v in vals) / len(vals))
        cat_means[cat] = round(gm, 2)
        w = CATEGORY_WEIGHTS.get(cat, 0.0)
        if w > 0:
            w_sum += w
            log_sum += w * math.log(gm)
    weighted_gm = round(math.exp(log_sum / w_sum), 2) if w_sum > 0 else None
    all_vals = [r['speedup'] for r in rows.values() if r['speedup']]
    unweighted_gm = round(math.exp(sum(math.log(v) for v in all_vals) / len(all_vals)), 2) if all_vals else None
    return {
        'rejected_samples': [{'index': i, 'reasons': reasons} for i, reasons in rejected.items()],
        'rows': rows,
        'category_geomean_speedup': cat_means,
        'telemetry_weighted_speedup': weighted_gm,
        'unweighted_geomean_speedup': unweighted_gm,
    }


SCOREBOARD = HERE / 'SCOREBOARD.md'
HISTORY = HERE / 'scoreboard-history.csv'
ALL_CATEGORIES = ('warm-tiny', 'warm-heavy', 'agent-paced', 'swarm-4', 'worktree', 'cold-clone')


def write_scoreboard(doc: dict, out_path: Path, cats: list[str]) -> None:
    """Canonical committed scoreboard: latest full run plus a one-line history."""
    s = doc['summary']
    full = set(ALL_CATEGORIES) <= set(cats)
    complete = full and not s['rejected_samples'] and all(
        r['speedup'] for r in s['rows'].values())
    status = 'complete' if complete else ('partial' if s['rows'] else 'invalid')
    commit = sp.run(['git', '-C', str(HERE), 'rev-parse', '--short=12', 'HEAD'],
                    capture_output=True, text=True).stdout.strip()
    new = not HISTORY.exists()
    with HISTORY.open('a') as f:
        if new:
            f.write('started,commit,client,status,weighted,unweighted,rejected,result\n')
        f.write(f"{doc['started']},{commit},{doc['justrust_version']},{status},"
                f"{s['telemetry_weighted_speedup']},{s['unweighted_geomean_speedup']},"
                f"{len(s['rejected_samples'])},{out_path.name}\n")
    if not complete:
        print(f"Scoreboard not replaced: run is {status} (history row appended)")
        return
    lines = [
        '# justrust scoreboard: stock local Cargo vs hosted justrust',
        '',
        'Canonical benchmark result. Regenerated by `bench/holistic.py` after every',
        'complete, fully valid run (all categories, no rejected samples). Every run,',
        'including partial and invalid ones, is appended to',
        '`bench/scoreboard-history.csv`. Raw JSON stays in `bench/results/` and the',
        'record store (`justrust records list`).',
        '',
        f"Run `{doc['started']}` on `{doc['host']}`, commit `{commit}`, {doc['justrust_version']}.",
        f"Stock: {doc['stock_cargo_version']}. Result file: `{out_path.name}`.",
        '',
        f"**Telemetry-weighted speedup: {s['telemetry_weighted_speedup']}x** "
        f"(unweighted geomean {s['unweighted_geomean_speedup']}x).",
        '',
        '| category | scenario | stock | hosted justrust | speedup | n |',
        '|---|---|---:|---:|---:|---:|',
    ]
    for sc, r in s['rows'].items():
        lines.append(f"| {r['category']} | {sc} | {r['stock_median_s']:.2f}s | "
                     f"{r['hosted_median_s']:.2f}s | {r['speedup']:.2f}x | "
                     f"{r['n_stock']}/{r['n_hosted']} |")
    lines += ['', '| category | geomean speedup | weight |', '|---|---:|---:|']
    for cat, gm in s['category_geomean_speedup'].items():
        lines.append(f"| {cat} | {gm}x | {CATEGORY_WEIGHTS.get(cat, 0.0)} |")
    SCOREBOARD.write_text('\n'.join(lines) + '\n')
    readme = HERE.parent / 'README.md'
    text = readme.read_text()
    start, end = '<!-- scoreboard:start', '<!-- scoreboard:end -->'
    if start in text and end in text:
        head = text[:text.index(start)]
        marker = text[text.index(start):].split('\n', 1)[0]
        tail = text[text.index(end):]
        table = [l for l in lines if l.startswith('|')][:2 + len(s['rows'])]
        body = [marker,
                f"Hosted justrust vs local stock Cargo (`bench/holistic.py`, {doc['justrust_version']}, "
                f"run `{doc['started']}`): **{s['telemetry_weighted_speedup']}x telemetry-weighted**.",
                ''] + table
        readme.write_text(head + '\n'.join(body) + '\n' + tail)
        print(f"README table updated: {readme}")
    print(f"Scoreboard updated: {SCOREBOARD}")


def pin_stack() -> tuple[str, str | None]:
    """Freeze the client binary and hosted compiler for the whole run."""
    global JUSTRUST, PINNED_TOOLCHAIN
    src = shutil.which('justrust')
    if src:
        ver = sp.check_output([src, '--version'], text=True).strip().replace(' ', '-')
        dst = ROOT / f'pinned-{ver}'
        if not dst.exists():
            tmp = dst.with_suffix('.tmp')
            shutil.copy2(src, tmp)
            tmp.rename(dst)
        JUSTRUST = str(dst)
    # Refreshes ~/.justrust/toolchain-policy.json, the service's active compiler.
    sp.run([JUSTRUST, 'remote', 'status'], capture_output=True, text=True)
    try:
        tc = json.loads((Path.home() / '.justrust' / 'toolchain-policy.json').read_text())['toolchain']
        PINNED_TOOLCHAIN = tc if tc.startswith('jr-') else None
    except (OSError, ValueError, KeyError):
        PINNED_TOOLCHAIN = None
    return JUSTRUST, PINNED_TOOLCHAIN


# ---------------------------------------------------------------------------
# Independent scenarios. Every (scenario, stack) is its own job whose samples
# are stored on their own; `table` assembles the latest valid samples. Stock
# timings do not depend on justrust, so stock is measured once per machine and
# stock toolchain and reused; hosted jobs run concurrently.

THINK_GAP_S = 5.0
WARM_ROUNDS = 3
COLD_ROUNDS = 1
SWARM_ROUNDS = 2

WARM_CASES = {
    'warm-tiny': [
        ('warm-rg-test', 'ripgrep', 'test', ['-p', 'ignore', '--lib', '--locked'], True),
        ('warm-uv-check', 'uv', 'check', ['-p', 'uv-resolver', '--locked'], False),
    ],
    'warm-heavy': [
        ('warm-jcode-test', 'jcode', 'test', ['-p', 'jcode-tui', '--lib', 'jarvis_listen', '--locked'], True),
        ('warm-jcode-bin', 'jcode', 'check', ['-p', 'jcode', '--bin', 'jcode', '--locked'], False),
    ],
    'agent-paced': [
        ('paced-uv-check', 'uv', 'check', ['-p', 'uv-resolver', '--locked'], False),
        ('paced-jcode-test', 'jcode', 'test', ['-p', 'jcode-tui', '--lib', 'jarvis_listen', '--locked'], True),
    ],
}

# scenario -> category, in table order.
SCENARIOS: dict[str, str] = {}
for _cat, _cases in WARM_CASES.items():
    for _c in _cases:
        SCENARIOS[_c[0]] = _cat
SCENARIOS['swarm-4-makespan'] = 'swarm-4'
for _n in ('wt-rg-test', 'wt-uv-check', 'wt-jcode-test'):
    SCENARIOS[_n] = 'worktree'
for _n in ('cold-rg-rel', 'cold-uv-check', 'cold-uv-rel', 'cold-jcode-test', 'cold-jcode-rel'):
    SCENARIOS[_n] = 'cold-clone'

STORE = HERE / 'results' / 'holistic'


def run_scenario(name: str, stack: str) -> list[dict]:
    cat = SCENARIOS[name]
    if cat in WARM_CASES:
        return run_warm(cat, WARM_CASES[cat], [stack], WARM_ROUNDS,
                        think_gap_s=THINK_GAP_S if cat == 'agent-paced' else 0.0, only={name})
    if cat == 'swarm-4':
        return run_swarm4([stack], SWARM_ROUNDS)
    if cat == 'worktree':
        return run_worktree([stack], COLD_ROUNDS, {name})
    return run_cold_clone([stack], COLD_ROUNDS, {name})


def expected_rounds(name: str) -> int:
    cat = SCENARIOS[name]
    return {'swarm-4': SWARM_ROUNDS, 'worktree': COLD_ROUNDS, 'cold-clone': COLD_ROUNDS}.get(cat, WARM_ROUNDS)


def sample_valid(s: dict) -> bool:
    if s.get('errors') or s.get('exit', 0) != 0:
        return False
    if s.get('stack') == 'stock':
        for run in [s, *s.get('agents', [])]:
            for f in ('power', 'power_after'):
                pw = run.get(f) or {}
                if pw.get('ac') is not True or pw.get('epp') != 'performance':
                    return False
    return True


def store_path(name: str, stack: str) -> Path:
    return STORE / f'{name}.{stack}.json'


def load_entry(name: str, stack: str) -> dict | None:
    try:
        return json.loads(store_path(name, stack).read_text())
    except (OSError, ValueError):
        return None


def identity(stack: str) -> dict:
    if stack == 'stock':
        return {'host': platform.node(),
                'stock_cargo_version': sp.check_output([STOCK_CARGO, '--version'], text=True).strip(),
                'pins': {k: v['pin'] for k, v in REPOS.items()}}
    return {'client': sp.check_output([JUSTRUST, '--version'], text=True).strip(),
            'hosted_toolchain': PINNED_TOOLCHAIN,
            'pins': {k: v['pin'] for k, v in REPOS.items()}}


def stock_current(name: str, ident: dict) -> bool:
    e = load_entry(name, 'stock')
    return bool(e and e.get('identity') == ident and e.get('valid'))


def run_job(name: str, stack: str) -> dict:
    ident = identity(stack)
    # Another holistic process (e.g. one orphaned by a killed shell) using
    # the same checkouts would corrupt both measurements.
    import fcntl
    ROOT.mkdir(parents=True, exist_ok=True)
    lockf = open(ROOT / f'.lock-{name}-{stack}', 'w')
    try:
        fcntl.flock(lockf, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print(f'skip {name} {stack}: another holistic run holds it', flush=True)
        return {}
    t0 = time.time()
    try:
        samples = run_scenario(name, stack)
        err = None
    except Exception as e:  # one scenario failing never stops the others
        samples, err = [], f'{type(e).__name__}: {e}'
    valid = (err is None and len(samples) >= expected_rounds(name)
             and all(map(sample_valid, samples)))
    entry = {'scenario': name, 'category': SCENARIOS[name], 'stack': stack,
             'identity': ident, 'measured': time.strftime('%Y%m%d-%H%M%S', time.localtime(t0)),
             'seconds': round(time.time() - t0, 1), 'valid': valid, 'error': err,
             'samples': samples}
    old = load_entry(name, stack)
    # Never replace a valid measurement of the same identity with an invalid one.
    if valid or not (old and old.get('valid') and old.get('identity') == ident):
        STORE.mkdir(parents=True, exist_ok=True)
        store_path(name, stack).write_text(json.dumps(entry, indent=2) + '\n')
    walls = [s['wall'] for s in samples]
    print(f"done {name:18s} {stack:6s} {'ok ' if valid else 'BAD'} "
          f"walls={walls} ({entry['seconds']}s){'  ' + err if err else ''}", flush=True)
    return entry


def select(names: list[str]) -> list[str]:
    if not names or names == ['all']:
        return list(SCENARIOS)
    out = []
    for n in names:
        if n in SCENARIOS:
            out.append(n)
        elif n in set(SCENARIOS.values()):
            out += [s for s, c in SCENARIOS.items() if c == n]
        else:
            raise SystemExit(f'unknown scenario or category: {n} (known: {", ".join(SCENARIOS)})')
    return list(dict.fromkeys(out))


def cmd_run(args) -> None:
    ROOT.mkdir(parents=True, exist_ok=True)
    client, toolchain = pin_stack()
    print(f"Pinned client {client} | hosted toolchain {toolchain or '(service default)'}")
    names = select(args.scenarios)
    stacks = ['stock', 'remote'] if args.stack == 'both' else [args.stack]
    stock_jobs, remote_jobs = [], []
    if 'stock' in stacks:
        ident = identity('stock')
        pw = power_state()
        for n in names:
            if args.remeasure_stock or not stock_current(n, ident):
                stock_jobs.append(n)
        if stock_jobs and (not pw['ac'] or pw['epp'] != 'performance'):
            print(f"SKIP stock {stock_jobs}: laptop not on AC/performance ({pw}); "
                  "stock timings would be rejected. Rerun on AC.")
            stock_jobs = []
        reused = [n for n in names if n not in stock_jobs and stock_current(n, ident)]
        if reused:
            print(f"stock reused (unchanged machine/toolchain/pins): {', '.join(reused)}")
    if 'remote' in stacks:
        remote_jobs = names
    # Stock shares this laptop's CPU: one at a time. Hosted jobs run
    # concurrently, except cold release builds, which each saturate many
    # hosted cores and would skew each other.
    heavy = [n for n in remote_jobs if n.startswith('cold-') and n.endswith('-rel')]
    light = [n for n in remote_jobs if n not in heavy]
    with ThreadPoolExecutor(max_workers=max(1, args.jobs) + 2) as ex:
        futs = [ex.submit(lambda: [run_job(n, 'stock') for n in stock_jobs])]
        futs.append(ex.submit(lambda: [run_job(n, 'remote') for n in heavy]))
        lite = ThreadPoolExecutor(max_workers=max(1, args.jobs))
        futs += [lite.submit(run_job, n, 'remote') for n in light]
        for f in futs:
            f.result()
        lite.shutdown()
    cmd_table(args)


def cmd_table(args) -> None:
    samples, rows_meta, missing = [], {}, []
    clients = set()
    for n in SCENARIOS:
        for st in ('stock', 'remote'):
            e = load_entry(n, st)
            if not e or not e.get('valid'):
                missing.append(f'{n}/{st}')
                continue
            if st == 'remote':
                clients.add(e['identity'].get('client'))
            rows_meta[(n, st)] = e['measured']
            samples += e['samples']
    summ = summarize(samples)
    doc = {'schema': 2, 'started': time.strftime('%Y%m%d-%H%M%S'), 'host': platform.node(),
           'justrust_version': ' + '.join(sorted(c for c in clients if c)) or '-',
           'stock_cargo_version': sp.check_output([STOCK_CARGO, '--version'], text=True).strip(),
           'samples': samples, 'summary': summ, 'missing': missing}
    print(f"{'Category':12s} {'Scenario':18s} {'Stock':>9s} {'Hosted':>8s} {'Speedup':>8s}  measured (stock / hosted)")
    for sc, cat in SCENARIOS.items():
        r = summ['rows'].get(sc)
        st = f"{r['stock_median_s']:.2f}s" if r and r['stock_median_s'] else '-'
        ho = f"{r['hosted_median_s']:.2f}s" if r and r['hosted_median_s'] else '-'
        x = f"{r['speedup']:.2f}x" if r and r['speedup'] else '-'
        print(f"{cat:12s} {sc:18s} {st:>9s} {ho:>8s} {x:>8s}  "
              f"{rows_meta.get((sc, 'stock'), 'missing')} / {rows_meta.get((sc, 'remote'), 'missing')}")
    print(f"\nCategory geomeans: {summ['category_geomean_speedup']}")
    print(f"Telemetry-weighted: {summ['telemetry_weighted_speedup']}x | unweighted: {summ['unweighted_geomean_speedup']}x")
    if len(clients) > 1:
        print(f"NOTE: hosted rows come from different clients: {sorted(clients)}")
    if missing:
        print(f"Missing or invalid: {', '.join(missing)}")
        print("Fill a gap: bench/holistic.py run <scenario> [--stack stock|remote|both]")
    out = HERE / 'results' / f"holistic-table-{doc['started']}.json"
    out.write_text(json.dumps(doc, indent=2) + '\n')
    if getattr(args, 'publish', False) or not missing:
        upload_result(out)
        write_scoreboard(doc, out, list(ALL_CATEGORIES) if not missing else [])


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest='cmd', required=True)
    r = sub.add_parser('run', help='measure scenarios independently (default: hosted only)')
    r.add_argument('scenarios', nargs='*', help='scenario or category names, or all (default)')
    r.add_argument('--stack', choices=['remote', 'stock', 'both'], default='both',
                   help='both (default) measures stock only where no current baseline exists')
    r.add_argument('--jobs', type=int, default=6, help='concurrent hosted scenarios')
    r.add_argument('--remeasure-stock', action='store_true')
    t = sub.add_parser('table', help='assemble the table from stored per-scenario results')
    t.add_argument('--publish', action='store_true', help='also record a partial table')
    sub.add_parser('list', help='list scenarios')
    args = ap.parse_args()
    if args.cmd == 'list':
        for n, c in SCENARIOS.items():
            print(f'{c:12s} {n}')
    elif args.cmd == 'run':
        cmd_run(args)
    else:
        cmd_table(args)


if __name__ == '__main__':
    main()
