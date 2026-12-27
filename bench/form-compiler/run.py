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
MODULES = 'Policy Check Arena Parse Emit Shape Session Names Snapshot Window Aot'
PROFILE = 'fe9f6c08b52c2f6dba7e96db51f19856a3a318cfd967bcb2baf2cae4b001179b'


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
        if line.startswith(('work jrReady ', 'work jrSameAbi ', 'work jrAdmit ')):
            print(line)
    print('Checked Form v2:', MODULES, flush=True)


def reject_mutations(form, work):
    # Refresh only the implementation identity. The retained flow, law and
    # price requirements must reject a semantic or a work regression.
    cases = [
        ('Policy', 'if dirty != 0 goto deny', 'if dirty == 0 goto deny', 'ArchFlow_jrReady'),
        ('Policy', 'if newTail > oldTail goto deny', 'if newTail < oldTail goto deny',
         'ArchFlow_jrAdmit'),
        ('Policy', 'if wins < 30 goto deny', 'if wins < 2 goto deny', 'jrRowEvidence'),
        ('Policy', 'if current != expected goto deny',
         'current = current\nif current != expected goto deny', 'jrReadyPrice'),
        ('Emit', 'store16 p 0xd801', 'store16 p 0xd831', 'ArchFlow_jrBinaryCode'),
        ('Aot', 'rel = rel -% pc', 'rel = rel - pc', 'ArchFlow_jrArmOperand'),
        ('Aot', 'return 0x1a9f87e0', 'return 0x1a9f97e0', 'ArchFlow_jrArmResult'),
        ('Aot', 'store32 out 0xb94013e0 28', 'store32 out 0xb94017e0 28',
         'ArchFlow_jrArmEmit'),
        ('Aot', 'if blocked != 0 goto failed', 'if blocked == 0 goto failed',
         'ArchFlow_jrExport'),
        ('Aot', 'if bytes < n goto invalid', 'if bytes > n goto invalid',
         'ArchFlow_jrExport_check'),
        ('Window', 'b = load64 q\nif a != b goto trim', 'b = load64 p\nif a != b goto trim',
         'ArchFlow_jrPrefix_words'),
        ('Window', 'if b != 125 goto trim', 'if b == 125 goto trim', 'ArchFlow_jrSuffix_trim'),
        ('Window', 'if q > before goto clear', 'if q < before goto clear', 'ArchFlow_jrCarry_again'),
        ('Names', 'if found == key goto known', 'if found != 0 goto known', 'ArchFlow_jrIntern_again'),
        ('Snapshot', 'y = load8 q', 'y = load8 p', 'ArchFlow_jrSpanEqual_tail'),
        ('Snapshot', 'if same != 0 goto next', 'if same == 0 goto next', 'ArchFlow_jrDiff_again'),
        ('Check', 'if id >= best goto again', 'if id < best goto again', 'ArchFlow_jrRunChecks_again'),
        ('Session', 'unused = call jrEmit p item id',
         'unused = call jrEmit p item id\nunused = call jrEmit p item id', 'ArchFlow_jrBuild_again'),
        ('Session', 'unused = call jrEmit p item id',
         'unused = call jrEmit p item id\nunused = call jrEmit p item id', 'jrBuildCalls'),
    ]
    for stem, old, new, expected in cases:
        root = work / expected
        root.mkdir()
        for source in HERE.glob('*.form'):
            shutil.copyfile(source, root / source.name)
        module = root / (stem + '.form')
        contents = module.read_text()
        if contents.count(old) != 1:
            raise SystemExit(f'{expected}: mutation anchor changed')
        module.write_text(contents.replace(old, new))
        names = [stem] + [s.split()[1] for s in contents.splitlines() if s.startswith('import ')]
        # Each mutated module has only direct layout imports, no transitive ones.
        digest = hashlib.sha256()
        for name in names:
            digest.update(name.encode() + b'\0' + (root / (name + '.form')).read_bytes() + b'\0')
        plan = root / 'Architecture.form'
        lines = plan.read_text().splitlines()
        for i, line in enumerate(lines):
            if line.startswith('module ' + stem + ' '):
                lines[i] = f'module {stem} {digest.hexdigest()}'
        if expected == 'jrRowEvidence':
            # Endorse an implausibly low threshold in the flow too. The law
            # still demands 30 wins independently of that comparison.
            flow = next(i for i, s in enumerate(lines) if s.startswith('flow jrAdmit '))
            lines[flow] = lines[flow].replace('(n 0x1e)', '(n 0x2)')
        if expected == 'jrBuildCalls':
            # Even changing the flow plan to endorse the duplicate call must
            # fail the separately stated induction over the actual loop.
            call = 'c2 (plus x4 (mul v11 (n 0x20))) v10 v11'
            cut = next(i for i, s in enumerate(lines) if s.startswith('cut jrBuild again '))
            nested = f'{call} (fun (extra : V) => {call}'
            lines[cut] = lines[cut].replace(call, nested) + ')'
        plan.write_text('\n'.join(lines) + '\n')
        result = subprocess.run([form, '--check', module], cwd=root, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        if result.returncode != 1 or f'declaration {expected} failed type checking' not in result.stdout:
            raise SystemExit(f'Expected rejection at {expected}: {result.stdout[-700:]}')
        print('Rejected mutation:', expected, flush=True)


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
    for file in ['host.rs', 'build.rs', 'cases.rs', 'files.rs', 'sessions.rs', 'revisions.rs', 'aot.rs']:
        shutil.copyfile(HERE / file, root / file)


def corpus(root, revision):
    # A coverage probe of *committed* client source, not an upload of a dirty
    # working tree. Only regular .rs blobs in src/ are sent to the test host.
    def git(*args):
        return subprocess.check_output(['git', *args], cwd=HERE.parents[1])

    commit = git('rev-parse', '--verify', '--end-of-options', revision + '^{commit}').strip().decode('ascii')
    blobs = []
    for entry in git('ls-tree', '-rz', commit, '--', 'src/').split(b'\0'):
        if not entry.endswith(b'.rs'):
            continue
        mode, kind, oid = entry.split(b'\t', 1)[0].split()
        if kind != b'blob' or mode not in (b'100644', b'100755'):
            raise SystemExit('Unexpected non-regular .rs entry')
        blobs.append(oid.decode('ascii'))
    if not blobs:
        raise SystemExit('No src/ Rust sources in this revision')
    with (root / 'corpus.bin').open('wb') as out:
        out.write(commit.encode('ascii') + b'\n')
        out.write(len(blobs).to_bytes(4, 'little'))
        for oid in blobs:
            data = git('cat-file', 'blob', oid)
            out.write(len(data).to_bytes(4, 'little'))
            out.write(data)
    shutil.copyfile(HERE / 'coverage.rs', root / 'coverage.rs')
    with (root / 'host.rs').open('a') as host:
        host.write('\nmod coverage;\n')
    print('Hosted source coverage:', commit, len(blobs), 'files', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--form', type=Path, default=os.environ.get(
        'FORM', HERE.parents[2] / 'form-lang' / 'form'))
    parser.add_argument('--check', action='store_true', help='Only check Form and its flow plan')
    parser.add_argument('--controls', action='store_true', help='Test proof rejection on modified copies')
    parser.add_argument('--measure', action='store_true', help='Include alternating session measurements')
    parser.add_argument('--coverage', metavar='REV',
                        help='Send the committed src/**/*.rs at REV for hosted, check-only file coverage')
    args = parser.parse_args()
    if (args.measure or args.coverage) and args.check:
        parser.error('--measure and --coverage require hosted tests')
    form = args.form.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='jr-form-', dir=os.getenv('JCODE_SCRATCH_DIR')) as tmp:
        work = Path(tmp).resolve()
        root = work / 'pilot'
        root.mkdir()
        checked(form, work, root / 'asm')
        if args.controls:
            reject_mutations(form, work)
        if args.check:
            return
        package(root)
        if args.coverage:
            corpus(root, args.coverage)
        cmd = ['justrust', 'test', '--remote', '--release', '--locked', '--lib', '--',
               '--test-threads=1', '--nocapture']
        if args.measure:
            cmd.append('--include-ignored')
        raise SystemExit(subprocess.run(cmd, cwd=root).returncode)


if __name__ == '__main__':
    main()
