"""Fixed macOS worker, invoked with system Python -IS. No project interpreter.

The caller has already authenticated the host and validated the Mach-O images
or package. This is a trusted-code operation, not tenant isolation. Never use
on a shared runner or give a hosted operation a signing identity.
"""
import base64
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import tempfile
import unicodedata

LIMIT = 512 << 20
PATH = '/usr/bin:/bin:/usr/sbin:/sbin'


def require(ok, message):
    if not ok:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


class Window(io.RawIOBase):
    """Apply backpressure to the wire, including compressed input."""
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.done = False
        self.pending = b''
        self.total = 0

    def readable(self):
        return True

    def readinto(self, out):
        if self.done or not len(out):
            return 0
        if not self.pending:
            header = self.reader.read(4)
            require(len(header) == 4, 'incomplete Mac upload')
            size = int.from_bytes(header, 'big')
            if size == 0:
                require(not self.reader.read(1), 'trailing Mac upload')
                self.done = True
                return 0
            self.total += size
            require(size <= 65536 and self.total <= LIMIT + (4 << 20), 'invalid Mac upload size')
            self.pending = self.reader.read(size)
            require(len(self.pending) == size, 'truncated Mac upload')
            self.writer.write(b'\x01')
            self.writer.flush()
        n = min(len(self.pending), len(out))
        out[:n] = self.pending[:n]
        self.pending = self.pending[n:]
        return n


def receive(reader, files, root):
    require(1 <= len(files) <= 256 and sum(f[0] for f in files) <= LIMIT,
            'invalid input count or total size')
    paths = []
    for index, (length, digest) in enumerate(files):
        require(0 < length <= LIMIT, 'invalid input size')
        path = root / ('input-%d' % index)
        h = hashlib.sha256()
        with path.open('xb') as dest:
            while length:
                part = reader.read(min(1 << 20, length))
                require(part, 'truncated Mac input')
                h.update(part)
                dest.write(part)
                length -= len(part)
        require(h.hexdigest() == digest, 'Mac input SHA-256 mismatch')
        paths.append(path)
    require(not reader.read(1), 'extra bytes in Mac input')
    return paths


def unpack(path, root):
    require(path.stat().st_size <= 2 << 20, 'oversized Xcode upload')
    with gzip.open(path, 'rb') as gz:
        contents = gz.read((16 << 20) + 1)
    require(len(contents) <= 16 << 20, 'oversized Xcode snapshot')
    source = json.loads(contents)
    require(source['schema'] == 1 and 1 <= len(source['files']) <= 4096, 'invalid Xcode snapshot')
    names = {}
    for entry in source['files']:
        parts = entry['path'].split('/')
        require(all(p not in ('', '.', '..') and ':' not in p and '\\' not in p
                    and not any(ord(c) < 32 for c in p) for p in parts), 'unsafe Xcode path')
        dest = root
        for i, part in enumerate(parts):
            dest = dest / part
            folded = unicodedata.normalize('NFD', str(dest).casefold())
            directory = i + 1 < len(parts)
            if folded in names:
                require(directory and names[folded] == (dest, True), 'colliding Xcode paths')
            else:
                names[folded] = (dest, directory)
                if directory:
                    dest.mkdir(mode=0o700)
        with dest.open('xb') as output:
            output.write(base64.b64decode(entry['data'], validate=True))
        if entry['executable']:
            dest.chmod(0o700)


def run(args, cwd, env, timeout=300):
    # Leave stdout exclusively for the receipt and verified executable.
    process = subprocess.Popen(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                               stdout=sys.stderr, stderr=sys.stderr, start_new_session=True)
    try:
        code = process.wait(timeout=timeout)
    finally:
        if process.poll() is None:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
    if code:
        print('Mac operation failed: %s (exit %d)' % (Path(args[0]).name, code), file=sys.stderr)
        raise SystemExit(code if 0 < code < 126 else 1)


def xcode(root, request, source, env):
    job = request['job']
    tree = root / 'source'
    tree.mkdir()
    unpack(source, tree)
    project = job['project']
    require(Path(project).name == project and project.endswith('.xcodeproj') and
            (tree / project / 'project.pbxproj').is_file(), 'missing Xcode project')
    product = job['product']
    require(product is None or (product not in ('', '.', '..') and Path(product).name == product),
            'invalid product name')
    derived = root / 'derived'
    args = ['/usr/bin/xcodebuild', '-project', project, '-scheme', job['scheme'],
            '-configuration', 'Release', '-sdk', 'macosx', '-destination',
            'platform=macOS,arch=' + request['cpu'], '-derivedDataPath', derived,
            '-disableAutomaticPackageResolution', '-skipPackageUpdates',
            'CODE_SIGN_STYLE=Manual', 'DEVELOPMENT_TEAM=', 'CODE_SIGN_IDENTITY=-']
    args.extend(['test'] if job['test'] else ['CODE_SIGNING_ALLOWED=NO', 'build'])
    run(args, tree, env, 900)
    if product is not None:
        file = derived / 'Build' / 'Products' / 'Release' / product
        require(file.resolve(strict=True) == file, 'redirected Xcode product')
        return file


def image(root, request, app, mode, cli, env, tools):
    job = request['job']
    a = job['actions']
    identity = job['developer_id']
    signing = identity is not None or a['ad_hoc']
    if job['link']:
        run([cli, 'macos-link', 'finish', app, '--out', root / 'app'], root, tools)
        app = root / 'app'
    app.chmod(0o700)
    run(['/usr/bin/lipo', app, '-verify_arch', request['cpu']], root, env)
    if identity is not None:
        require(mode != 'hosted' and not a['ad_hoc'] and not a['run'] and not job['link']
                and re.fullmatch('[A-Za-z0-9][A-Za-z0-9.-]{0,127}', identity),
                'Developer ID requires a trusted, approved executable on your own Mac')
        # The public fingerprint and signing key remain on this Mac. The
        # installed helper verifies both the input digest and Apple chain.
        run([cli, 'sign-release', '--input', app, '--output', root / 'signed',
             '--target', request['target'], '--sha256', request['files'][0][1],
             '--identifier', identity, '--execute'], root, tools, 650)
        app = root / 'signed'
    elif a['ad_hoc']:
        run(['/usr/bin/codesign', '--force', '--sign', '-', '--timestamp=none', app], root, env)
    if a['verify'] or signing:
        run(['/usr/bin/codesign', '--verify', '--strict', '--verbose=2', app], root, env)
    if a['gatekeeper']:
        run(['/usr/sbin/spctl', '--assess', '--type', 'execute', '--verbose=4', app], root, env)
    if a['run']:
        before = sha(app.read_bytes())
        work = root / 'run'
        work.mkdir()
        run([app], work, env)
        require(stat.S_ISREG(app.lstat().st_mode) and app.stat().st_size <= LIMIT
                and sha(app.read_bytes()) == before, 'executable changed during execution')
    if job['link'] or signing:
        return app


def helper(mode, home):
    if mode == 'local':
        return Path(sys.argv[2])
    # The public installer and the private relay have different fixed
    # locations. Never resolve a signing helper through the project or PATH.
    installed = home / '.local/bin/justrust'
    if mode == 'customer' and os.path.lexists(installed):
        return installed
    return home / '.cargo/bin/justrust'


def perform(root, request, paths, mode):
    job = request['job']
    kind = job['type']
    require(kind in ('image', 'tests', 'probe', 'xcode'), 'unknown Mac job')
    require(kind == 'tests' or len(paths) == (2 if kind == 'probe' else 1), 'unexpected inputs')
    cpu = request['cpu']
    require((cpu, request['target']) in [('arm64', 'aarch64-apple-darwin'),
                                         ('x86_64', 'x86_64-apple-darwin')], 'invalid target')
    if kind != 'image' or job['actions']['run']:
        require(os.uname().machine == cpu, 'native CPU required, refusing emulated execution')
    home = Path.home()
    cli = helper(mode, home)
    jr = Path(os.environ.get('JUSTRUST_HOME', home / '.justrust'))
    if kind in ('probe', 'xcode') or job.get('link'):
        require(not os.path.lexists(jr / 'no-local') and
                os.environ.get('JUSTRUST_LOCAL', '').strip().lower() not in
                ('0', 'false', 'no', 'off', 'never', 'disable'), 'compiles disabled on finishing Mac')
    temp = root / 'tmp'
    temp.mkdir()
    private = root / 'home'
    private.mkdir()
    env = {'PATH': PATH, 'HOME': str(private), 'CFFIXED_USER_HOME': str(private),
           'TMPDIR': str(temp) + '/', 'LC_ALL': 'C'}
    tools = {'PATH': PATH, 'HOME': str(home), 'JUSTRUST_HOME': str(jr),
             'TMPDIR': env['TMPDIR'], 'JUSTRUST_NO_TELEMETRY': '1', 'JUSTRUST_NO_UPDATE': '1'}
    if kind == 'probe':
        paths[0].rename(root / 'probe.sh')
        paths[1].rename(root / 'probe.m')
        run(['/bin/sh', root / 'probe.sh', job['check']], root, env)
    elif kind == 'tests':
        for i, test in enumerate(paths):
            test.chmod(0o700)
            run(['/usr/bin/lipo', test, '-verify_arch', cpu], root, env)
            work = root / ('test-%d' % i)
            work.mkdir()
            run([test] + ([job['filter']] if job['filter'] else []), work, env)
    elif kind == 'xcode':
        return xcode(root, request, paths[0], env)
    else:
        return image(root, request, paths[0], mode, cli, env, tools)


def main():
    mode = sys.argv[1]
    require(mode in ('local', 'customer', 'hosted'), 'invalid Mac route')
    require(sys.platform == 'darwin' and os.getuid() != 0, 'requires a non-root Mac user')
    require(mode != 'hosted' or os.uname().machine == 'arm64', 'expected private Apple Silicon Mac')
    os.umask(0o077)
    def interrupted(signum, _frame):
        raise SystemExit(128 + signum)
    for sig in (signal.SIGALRM, signal.SIGHUP, signal.SIGTERM):
        signal.signal(sig, interrupted)
    signal.alarm(1200)
    header = sys.stdin.buffer.readline(65536)
    require(header.endswith(b'\n'), 'bad Mac request')
    request = json.loads(header)
    require(request['schema'] == 1, 'unknown Mac request format')
    with tempfile.TemporaryDirectory(prefix='jr-mac-', dir='/private/tmp') as directory:
        root = Path(directory)
        reader = sys.stdin.buffer
        if request['window']:
            reader = io.BufferedReader(Window(reader, sys.stdout.buffer))
        if request['gzip']:
            with gzip.GzipFile(fileobj=reader, mode='rb') as incoming:
                paths = receive(incoming, request['files'], root)
        else:
            paths = receive(reader, request['files'], root)
        result = perform(root, request, paths, mode)
        data = b''
        if result is not None:
            require(stat.S_ISREG(result.lstat().st_mode) and result.stat().st_nlink == 1
                    and 0 < result.stat().st_size <= LIMIT, 'invalid native output')
            with result.open('rb') as image_file:
                data = image_file.read(LIMIT + 1)
            require(0 < len(data) <= LIMIT, 'invalid executable length')
    receipt = {'schema': 1, 'request': sha(header[:-1]), 'size': len(data), 'sha256': sha(data)}
    sys.stdout.buffer.write(json.dumps(receipt).encode('ascii') + b'\n')
    sys.stdout.buffer.write(data)


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, KeyError, EOFError, subprocess.TimeoutExpired) as error:
        print('Mac operation refused or failed: %s' % error, file=sys.stderr)
        sys.exit(1)
