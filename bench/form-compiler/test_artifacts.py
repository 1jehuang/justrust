"""Synthetic link evidence only. No target compiler, linker or execution needed."""
from pathlib import Path
from struct import pack_into
import tempfile
import unittest

if __package__:
    from .artifacts import TARGETS, verify
else:
    from artifacts import TARGETS, verify

LINUX, ARM_LINUX, MAC, ARM_MAC = TARGETS
IMAGE = b'\x90\x00\x66\x90\x31\xc0\x90\xc3'
TEXT, END = 320, 336


def fixture(length):
    data = bytearray(length)
    # An earlier identical copy in the segment but outside the code section.
    data[304:312] = data[END - len(IMAGE):END] = IMAGE
    return data


def elf(cpu=62, pie=False):
    data = fixture(END + 2 * 64)
    base = 0x400000
    loader = b'/lib64/ld-linux-x86-64.so.2\0' if cpu == 62 else b'/lib/ld-linux-aarch64.so.1\0'
    pack_into('<16sHHIQQQI6H', data, 0, b'\x7fELF\x02\x01\x01', 3 if pie else 2, cpu, 1,
              base + TEXT, 64, END, 0, 64, 56, 3, 64, 2, 0)
    # PT_INTERP, PT_LOAD, PT_DYNAMIC, then DT_FLAGS_1 and DT_NULL.
    pack_into('<II6Q', data, 64, 3, 4, 264, base + 264, 0, len(loader), len(loader), 1)
    pack_into('<II6Q', data, 120, 1, 5, 0, base, 0, END, END, 4096)
    pack_into('<II6Q', data, 176, 2, 4, 232, base + 232, 0, 32, 32, 8)
    pack_into('<QQ', data, 232, 0x6ffffffb, 0x08000000 if pie else 0)
    data[264:264 + len(loader)] = loader
    pack_into('<II4Q', data, END + 64, 0, 1, 6, base + TEXT, TEXT, END - TEXT)
    return data


def mach(cpu=0x01000007, legacy=False):
    data = fixture(END)
    base = 0x100000000
    pack_into('<8I', data, 0, 0xfeedfacf, cpu, 3 if cpu == 0x01000007 else 0,
              2, 3, 192 if legacy else 200, 0, 0)
    pack_into('<II16s4Q4I', data, 32, 0x19, 152, b'__TEXT', base, 4096, 0, END, 5, 5, 1, 0)
    pack_into('<16s16sQQI12xI', data, 104, b'__text', b'__TEXT', base + TEXT,
              END - TEXT, TEXT, 0x80000400)
    pack_into('<IIQQ', data, 184, 0x80000028, 24, TEXT, 0)  # LC_MAIN
    if legacy:
        pack_into('<4I', data, 208, 0x24, 16, 0x0a0c00, 0x0a0c00)
    else:
        pack_into('<6I', data, 208, 0x32, 24, 1, 0x0b0000, 0x0b0000, 0)
    return data


class ArtifactTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.path = Path(work.name) / 'fixture'

    def reject(self, data, target, image=IMAGE):
        self.path.write_bytes(data)
        with self.assertRaises(ValueError):
            verify(self.path, target, image)

    def changes(self, data, target, cases):
        self.path.write_bytes(data)
        verify(self.path, target, IMAGE)
        for label, offset, fmt, value in cases:
            with self.subTest(case=label):
                changed = data.copy()
                pack_into('<' + fmt, changed, offset, value)
                self.reject(changed, target)

    def test_only_requested_target(self):
        self.assertEqual(tuple(TARGETS), ('x86_64-unknown-linux-gnu', 'aarch64-unknown-linux-gnu',
                                          'x86_64-apple-darwin', 'aarch64-apple-darwin'))
        for target, data in [(LINUX, elf()), (ARM_LINUX, elf(183, pie=True)),
                             (MAC, mach(legacy=True)), (ARM_MAC, mach(0x0100000c))]:
            with self.subTest(target=target):
                self.path.write_bytes(data)
                self.assertIsNone(verify(self.path, target, IMAGE))
                for other in (*TARGETS, 'unknown'):
                    if target != other:
                        self.reject(data, other)

    def test_truncated_or_misplaced(self):
        for target, data in [(LINUX, elf()), (MAC, mach())]:
            for size in range(len(data)):
                with self.subTest(target=target, size=size):
                    self.reject(data[:size], target)
            self.reject(data, target, b'')
            self.reject(data, target, IMAGE + b'\0')
            data[END - 1] ^= 1  # Only the duplicate outside text still matches.
            self.reject(data, target)

    def test_elf(self):
        self.changes(elf(pie=True), LINUX, [
            ('32-bit', 4, 'B', 1), ('big endian', 5, 'B', 2), ('FreeBSD', 7, 'B', 9),
            ('object', 16, 'H', 1), ('shared library', 240, 'Q', 0),
            ('entry outside text', 24, 'Q', 0x400000 + 304),
            ('program table', 32, 'Q', 1 << 63), ('section table', 40, 'Q', 0),
            ('other interpreter', 280, 'B', 0), ('RWX segment', 124, 'I', 7),
            ('NX segment', 124, 'I', 4), ('outside segment', 152, 'Q', END - 1),
            ('zero fill', 404, 'I', 8), ('writable code', 408, 'Q', 7),
            ('data', 408, 'Q', 2), ('unmapped', 416, 'Q', 0), ('split', 432, 'Q', 15),
        ])

    def test_mach(self):
        self.changes(mach(), MAC, [
            ('fat', 0, 'I', 0xcafebabe), ('object', 12, 'I', 1), ('dylib', 12, 'I', 6),
            ('command count', 16, 'I', 2), ('command length', 36, 'I', 0),
            ('wrong segment', 40, '6s', b'__DATA'), ('outside segment', 80, 'Q', END - 1),
            ('RWX segment', 92, 'I', 7), ('NX segment', 92, 'I', 1),
            ('data', 104, '6s', b'__data'), ('unmapped', 136, 'Q', 0),
            ('split', 144, 'Q', 15), ('zero fill', 168, 'I', 0x80000401),
            ('not instructions', 168, 'I', 0), ('entry outside text', 192, 'Q', 304),
            ('no platform', 208, 'I', 0), ('iOS', 216, 'I', 2), ('simulator', 216, 'I', 7),
        ])
        self.changes(mach(legacy=True), MAC, [('legacy iOS', 208, 'I', 0x25)])


if __name__ == '__main__':
    unittest.main()
