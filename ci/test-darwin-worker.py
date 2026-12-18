"""Offline Mac input checks and native SDK acceptance using the same worker as SSH."""
import gzip
import io
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest

WORKER = Path(__file__).resolve().parents[1] / 'src/darwin_native/worker.py'
worker = runpy.run_path(str(WORKER))
sha = worker['sha']


def frame(data):
    return len(data).to_bytes(4, 'big') + data


class Receiver(unittest.TestCase):
    def test_only_fixed_install_locations(self):
        helper = worker['helper']
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            cargo = home / '.cargo/bin/justrust'
            installed = home / '.local/bin/justrust'
            self.assertEqual(helper('customer', home), cargo)
            installed.parent.mkdir(parents=True)
            installed.touch()
            self.assertEqual(helper('customer', home), installed)
            self.assertEqual(helper('hosted', home), cargo)

    def test_complete_compressed_input_before_execution(self):
        data = b'link input' * 20000
        compressed = gzip.compress(data)
        chunks = frame(compressed[:12]) + frame(compressed[12:])
        wire = chunks + frame(b'')

        def accept(stream, digest=sha(data)):
            ack = io.BytesIO()
            raw = worker['Window'](io.BytesIO(stream), ack)
            with tempfile.TemporaryDirectory() as tmp, io.BufferedReader(raw) as reader:
                with gzip.GzipFile(fileobj=reader) as incoming:
                    paths = worker['receive'](incoming, [(len(data), digest)], Path(tmp))
                    self.assertEqual(paths[0].read_bytes(), data)
            self.assertEqual(ack.getvalue(), b'\x01\x01')

        accept(wire)
        for bad in (chunks, wire[:-1], wire + b'!', chunks[:-1], frame(b'x' * 65537)):
            with self.assertRaises(ValueError):
                accept(bad)
        with self.assertRaises(ValueError):
            accept(wire, sha(b'other'))


def native(package, target):
    data = package.read_bytes()
    cpu = {'aarch64-apple-darwin': 'arm64', 'x86_64-apple-darwin': 'x86_64'}[target]
    actions = dict(ad_hoc=True, verify=True, run=True, gatekeeper=False)
    job = dict(type='image', link=True, actions=actions, developer_id=None)
    request = dict(schema=1, id='sdk-smoke', job=job, target=target, cpu=cpu,
                   gzip=True, window=False, files=[[len(data), sha(data)]])
    header = json.dumps(request).encode('ascii')
    output = subprocess.check_output(['/usr/bin/python3', '-IS', '-c', WORKER.read_text(), 'customer'],
                                     input=header + b'\n' + gzip.compress(data, 1), timeout=180)
    line, image = output.split(b'\n', 1)
    receipt = dict(schema=1, request=sha(header), size=len(image), sha256=sha(image))
    if not image or json.loads(line) != receipt:
        raise ValueError('SDK worker receipt mismatch')
    with tempfile.TemporaryDirectory() as tmp:
        app = Path(tmp) / 'app'
        app.write_bytes(image)
        app.chmod(0o700)
        subprocess.run(['/usr/bin/lipo', app, '-verify_arch', cpu], check=True)
        subprocess.run(['/usr/bin/codesign', '--verify', '--strict', app], check=True)
        if subprocess.check_output([app], cwd=tmp) != b'CoreMedia SDK link succeeded\n':
            raise ValueError('unexpected SDK application output')


if __name__ == '__main__':
    if len(sys.argv) == 1:
        unittest.main()
    else:
        native(Path(sys.argv[1]), sys.argv[2])
