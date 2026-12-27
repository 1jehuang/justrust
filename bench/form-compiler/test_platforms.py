"""Test the evidence boundary without compiling or executing any generated code."""
from hashlib import sha256
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from . import platforms as p
else:
    import platforms as p


class PlatformTests(unittest.TestCase):
    def setUp(self):
        self.lines = []
        self.images = {}
        for arch, (width, _) in p.IMAGES.items():
            slots = [bytes([i]) * width for i in range(p.SLOTS)]
            self.images[arch] = b''.join(slots)
            self.lines.extend(f'form-slot {arch} {i} {b.hex()}' for i, b in enumerate(slots))
        fake = {arch: (len(data) // p.SLOTS, sha256(data).hexdigest())
                for arch, data in self.images.items()}
        with self.assertRaises(ValueError):
            p.records('\n'.join(self.lines))  # Correct shape but not approved code.
        context = patch.dict(p.IMAGES, fake)
        context.start()
        self.addCleanup(context.stop)

    def test_reject_partial_duplicate_and_changed_images(self):
        good = '\n'.join(self.lines)
        self.assertEqual(p.records('running 1 test\n' + good + '\nok'), self.images)
        for bad in [good.split('\n', 1)[1], good.rsplit('\n', 1)[0], good[:-2],
                    good + '\n' + self.lines[-1], good.replace('x86_64', 'armv7'),
                    good.replace('0000', '0001', 1), good.replace(' 1 ', ' 0 ', 1)]:
            with self.subTest(changed=bad[:30]), self.assertRaises(ValueError):
                p.records(bad)

    def test_stage_only_matching_target_with_no_overwrite(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for target in p.TARGETS:
                arch = target.split('-')[0]
                other = 'aarch64' if arch == 'x86_64' else 'x86_64'
                with self.assertRaises(ValueError):
                    p.prepare_target(root / target, target, self.images[other])
                p.prepare_target(root / target, target, self.images[arch])
                with self.assertRaises(FileExistsError):
                    p.prepare_target(root / target, target, self.images[arch])
                path = root / target / 'images'
                self.assertEqual([f.name for f in path.iterdir()], [arch + '.s'])
                unit = 4 if arch == 'aarch64' else 1
                data = b''.join(int(s.split()[1], 16).to_bytes(unit, 'little')
                                for s in (path / (arch + '.s')).read_text().splitlines())
                self.assertEqual(data, self.images[arch])
            with self.assertRaises(ValueError):
                p.prepare_target(root / 'unknown', 'aarch64-apple-ios', self.images['aarch64'])

    def test_cross_link_is_not_native_execution(self):
        with (patch.object(p, 'linked'), patch.object(p.platform, 'system', return_value='Darwin'),
              patch.object(p.platform, 'machine', return_value='x86_64'),
              patch.object(p.subprocess, 'check_output', return_value='1\n') as run):
            for target in p.TARGETS:
                with self.assertRaises(ValueError):
                    p.native(None, target, None)
            run.assert_called_once_with(['/usr/sbin/sysctl', '-in', 'sysctl.proc_translated'], text=True)

    def test_native_verdict_requires_one_complete_target_result(self):
        target = p.TARGETS[0]
        good = f'form-abi {target} 90464 comparisons passed\n'
        p.check_results(target, good)
        for bad in ['', 'test result: ok', good * 2, good.replace('90464', '90463'),
                    good.replace(target, p.TARGETS[1])]:
            with self.assertRaises(ValueError):
                p.check_results(target, bad)


if __name__ == '__main__':
    unittest.main()
