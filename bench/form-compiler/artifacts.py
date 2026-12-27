"""Extra link evidence for trusted benchmark fixtures, not a loader or authenticity check."""
from pathlib import Path
import struct

_ELF = {'x86_64-unknown-linux-gnu': 62, 'aarch64-unknown-linux-gnu': 183}
_MACH = {'x86_64-apple-darwin': 0x01000007, 'aarch64-apple-darwin': 0x0100000c}
TARGETS = (*_ELF, *_MACH)


def _require(ok, message):
    if not ok:
        raise ValueError(message)


def _check_text(data, image, entry, sections):
    # ELF e_entry is a virtual address. Mach-O LC_MAIN uses a file offset.
    _require(entry and any(start <= entry < start + n for start, _, n in sections),
             'entry point outside nonwritable text')
    _require(any(data.find(image, off, off + n) >= 0 for _, off, n in sections),
             'image missing from nonwritable text')


def _elf(data, cpu, image):
    (ident, kind, machine, version, entry, phoff, shoff, _, ehsize, phsize,
     phnum, shsize, shnum, _) = struct.unpack_from('<16sHHIQQQI6H', data)
    # Linux toolchains emit either System V or GNU OSABI.
    _require(ident[:7] == b'\x7fELF\x02\x01\x01' and ident[7] in (0, 3)
             and machine == cpu and version == 1 and kind in (2, 3), 'wrong ELF target or type')
    _require(ehsize == 64 and phsize == 56 and shsize == 64
             and 64 <= phoff <= len(data) - phnum * phsize
             and 64 <= shoff <= len(data) - shnum * shsize, 'invalid ELF header tables')

    loads = []
    pie = False
    for i in range(phnum):
        tag, flags, off, addr, _, size, memsize, _ = struct.unpack_from(
            '<II6Q', data, phoff + i * phsize)
        _require(off + size <= len(data), 'truncated ELF segment')
        if tag == 1:  # PT_LOAD, PF_X without PF_W
            _require(size <= memsize, 'invalid ELF segment size')
            if flags & 3 == 1:
                loads.append((off, addr, size))
        elif tag == 2:  # PT_DYNAMIC: ET_DYN alone also admits shared libraries.
            for key, value in struct.iter_unpack('<QQ', data[off:off + size]):
                if key == 0:
                    break
                if key == 0x6ffffffb and value & 0x08000000:  # DT_FLAGS_1 / DF_1_PIE
                    pie = True
        elif tag == 3:  # PT_INTERP, when not statically linked
            loader = b'ld-linux-x86-64.so.2' if cpu == 62 else b'ld-linux-aarch64.so.1'
            _require(data[off:off + size].endswith(b'/' + loader + b'\0'), 'wrong ELF interpreter')
    _require(kind == 2 or pie, 'ELF is not an executable or PIE')

    text = []
    for i in range(shnum):
        _, tag, flags, addr, off, size = struct.unpack_from('<II4Q', data, shoff + i * shsize)
        _require(tag == 8 or off + size <= len(data), 'truncated ELF section')  # SHT_NOBITS
        # SHT_PROGBITS, SHF_ALLOC | SHF_EXECINSTR, not SHF_WRITE. Check both
        # the file and virtual mapping, not just the section's own flags.
        if tag == 1 and flags & 7 == 6:
            if any(lo <= off and off + size <= lo + n and addr == va + off - lo
                   for lo, va, n in loads):
                text.append((addr, off, size))
    _check_text(data, image, entry, text)


def _mach(data, cpu, image):
    magic, machine, _, kind, count, size, _, _ = struct.unpack_from('<8I', data)
    _require(magic == 0xfeedfacf and machine == cpu and kind == 2, 'wrong Mach-O target or type')
    pos, end = 32, 32 + size
    _require(end <= len(data), 'truncated Mach-O load commands')
    macos = False
    entry = 0
    text = []
    for _ in range(count):
        cmd, length = struct.unpack_from('<II', data, pos)
        _require(length >= 8 and length % 8 == 0 and pos + length <= end,
                 'invalid Mach-O load command')
        if cmd == 0x32:  # LC_BUILD_VERSION, PLATFORM_MACOS
            platform, _, _, tools = struct.unpack_from('<4I', data, pos + 8)
            _require(length == 24 + tools * 8 and platform == 1, 'expected macOS build version')
            macos = True
        elif cmd in (0x24, 0x25, 0x2f, 0x30):  # Legacy LC_VERSION_MIN_*
            _require(length == 16 and cmd == 0x24, 'expected macOS minimum version')
            macos = True
        elif cmd == 0x80000028:  # LC_MAIN
            _require(length == 24, 'invalid Mach-O entry command')
            entry, = struct.unpack_from('<Q', data, pos + 8)
        elif cmd == 0x19:  # LC_SEGMENT_64
            name, va, memsize, lo, n, _, prot, sections, _ = struct.unpack_from(
                '<16s4Q4I', data, pos + 8)
            _require(length == 72 + sections * 80 and n <= memsize and lo + n <= len(data),
                     'invalid Mach-O segment')
            if name.rstrip(b'\0') == b'__TEXT' and prot & 6 == 4:  # execute, not write
                for i in range(sections):
                    section, segment, addr, size, off, flags = struct.unpack_from(
                        '<16s16sQQI12xI', data, pos + 72 + i * 80)
                    # S_REGULAR with pure or some instructions, never zero-fill.
                    if (segment == name and section.rstrip(b'\0') == b'__text'
                            and flags & 0xff == 0 and flags & 0x80000400
                            and end <= off and lo <= off and off + size <= lo + n
                            and addr == va + off - lo):
                        text.append((off, off, size))
        pos += length
    _require(pos == end and macos, 'missing or invalid macOS load commands')
    _check_text(data, image, entry, text)


def verify(path: Path, target: str, image: bytes) -> None:
    """Require this exact nonempty image in linked, nonwritable target text."""
    _require(target in TARGETS, f'unsupported target: {target}')
    _require(image, 'empty emitted image')
    data = path.read_bytes()
    try:
        if target in _ELF:
            _elf(data, _ELF[target], image)
        else:
            _mach(data, _MACH[target], image)
    except struct.error as exc:
        raise ValueError(f'{path}: malformed or truncated {target} artifact') from exc
