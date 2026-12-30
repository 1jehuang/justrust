# /// script
# requires-python = "==3.12.*"
# dependencies = ["numpy==2.5.5", "pyopencl==2026.1.5"]
# ///
"""Trusted lab setup. No Rust source is read or translated by this launcher."""
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess as sp
import sys
import sysconfig
from tempfile import TemporaryDirectory

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
FORM = Path.home() / 'form-lang'
JAIL = ['/usr/bin/bwrap', '--die-with-parent', '--new-session', '--unshare-all',
        '--unshare-user', '--disable-userns', '--cap-drop', 'ALL', '--clearenv']


def transition(work, name, inputs, operands, change, bootstrap):
    """Lower one of the real Form Warp transitions, never a prebuilt pilot."""
    src = work / f'{name}.form'
    shutil.copyfile(FORM / 'experiments/warp' / src.name, src)
    queue = [src]
    for path in queue:
        for dep in re.findall(r'^import ([A-Za-z0-9_]+)', path.read_text(), re.M):
            dest = work / (dep + '.form')
            if not dest.exists():
                shutil.copyfile(FORM / 'FormLang' / dest.name, dest)
                queue.append(dest)
    # Cache only two binary instruction records, not OpenCL or user data.
    key = hashlib.sha256(bootstrap)
    for path in sorted(work.glob('*.form')):
        key.update(path.name.encode() + b'\0' + hashlib.sha256(path.read_bytes()).digest())
    cache = ROOT / 'target' / 'warp' / (key.hexdigest() + '.bin')
    fresh = sys.argv[1] == 'warp-verify' or not cache.is_file()
    if fresh:
        checker = JAIL + ['--ro-bind', FORM / 'form', '/form', '--bind', work, '/work',
                          '--chdir', '/work', '--remount-ro', '/', '--', '/form']
        sp.run(checker + ['--kind', 'form', f'/work/{name}.form', '/work/image.bin'],
               stdin=sp.DEVNULL, stdout=sp.DEVNULL, timeout=60, check=True)
        (work / 'Bad.form').write_text(src.read_text().replace(*change))
        bad = sp.run(checker + ['--check', '/work/Bad.form'], stdin=sp.DEVNULL,
                     capture_output=True, timeout=30)
        if bad.returncode != 1 or f'{name.lower()}Correct failed type checking'.encode() not in bad.stderr:
            raise ValueError(f'Form did not reject the changed {name}')
    raw = (work / 'image.bin' if fresh else cache).read_bytes()
    # Accept only fresh register writes and saturating subtraction. Both
    # operands come from checked instructions, not a copy of the source math.
    rows = list(struct.iter_unpack('<4Q', raw))
    if rows != [(2, i, a, b) for i, (a, b) in enumerate(operands, inputs)]:
        raise ValueError('unexpected Form transition image')
    if fresh:
        cache.parent.mkdir(exist_ok=True)
        cache.write_bytes(raw)
    code = []
    for _, dst, a, b in rows:
        code.append(f'uint r{dst} = r{a} > r{b} ? r{a} - r{b} : 0u;')
    return '\n'.join(code)


def slice_rows(work):
    bootstrap = hashlib.sha256((FORM / 'form').read_bytes()).digest()
    if bootstrap.hex() != (FORM / 'bootstrap/form.sha256').read_text().split()[0]:
        raise ValueError('Form bootstrap mismatch')
    (work / 'grant').mkdir()
    (work / 'debit').mkdir()
    grant = transition(work / 'grant', 'Grant', 2, [(0, 1), (0, 2)],
                       ('remaining - excess', 'remaining - allowance'), bootstrap)
    debit = transition(work / 'debit', 'Debit', 3, [(0, 2), (1, 2)],
                       ('fuel - taken', 'fuel - left'), bootstrap)
    header = work / 'slice.h'
    header.write_text(f'''static inline uint grant(uint r0, uint r1) {{
{grant}
return r3;
}}
static inline uint2 debit(uint r0, uint r1, uint r2) {{
{debit}
return (uint2)(r3, r4);
}}
''')
    return header


def run(header):
    node = Path('/dev/dri/renderD128')
    sysfs = Path('/sys/class/drm/renderD128').resolve(strict=True)
    pci = (sysfs / 'device').resolve(strict=True)
    if (not node.is_char_device() or node.stat().st_rdev != os.makedev(226, 128)
            or (pci / 'vendor').read_text().strip() != '0x8086'):
        raise ValueError('expected Intel renderD128')
    icd = '/etc/OpenCL/vendors/intel.icd'
    args = ['/usr/bin/timeout', '-k', '1s', '30s', '/usr/bin/prlimit', '--cpu=25',
            '--as=4294967296', '--core=0', '--nofile=128', '--fsize=1073741824', '--'] + JAIL
    for key, value in [('HOME', '/tmp'), ('XDG_RUNTIME_DIR', '/tmp'), ('OPENBLAS_NUM_THREADS', '1'),
                       ('PYOPENCL_NO_CACHE', '1'), ('NEO_CACHE_PERSISTENT', '0')]:
        args += ['--setenv', key, value]
    for src, dest in [(sys.base_prefix, '/python'), (sysconfig.get_path('purelib'), '/packages'),
                      ('/usr/lib', '/usr/lib'), (icd, icd), (pci, pci), (header, '/slice.h'),
                      (ROOT / 'target/release/jr-gpu', '/jr-gpu'), (HERE, '/lab'),
                      (ROOT / 'examples/palette.rs', '/palette.rs')]:
        args += ['--ro-bind', src, dest]
    args += ['--symlink', 'usr/lib', '/lib', '--symlink', 'usr/lib', '/lib64',
             '--dev', '/dev', '--proc', '/proc', '--dev-bind', node, node,
             '--dir', (pci / 'driver').resolve(strict=True),
             '--symlink', sysfs, '/sys/class/drm/renderD128', '--symlink', sysfs, '/sys/dev/char/226:128',
             '--symlink', pci, '/sys/bus/pci/devices/' + pci.name,
             '--symlink', '../renderD128', f'/dev/dri/by-path/pci-{pci.name}-render',
             '--size', '33554432', '--perms', '0700', '--tmpfs', '/tmp', '--chdir', '/tmp',
             '--remount-ro', '/', '--', '/python/bin/python3.12', '-I', '-B', '/lab/drive.py']
    return sp.run(args + sys.argv[1:]).returncode


if __name__ == '__main__':
    with (ROOT / 'run').open() as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit(75)
        with TemporaryDirectory(dir=os.environ.get('JCODE_SCRATCH_DIR')) as tmp:
            sys.exit(run(slice_rows(Path(tmp))))
