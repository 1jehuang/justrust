"""Check the whole named Linux interface on a real Mac. No SDK extraction."""
import ctypes
import os
from pathlib import Path
import platform

root = Path(__file__).resolve().parents[1] / 'src/darwin_cross'
if platform.system() != 'Darwin' or platform.machine() not in ('x86_64', 'arm64'):
    raise SystemExit('expected an Intel or Apple Silicon Mac')

missing = []
count = 0
for section in (root / 'imports.txt').read_text(encoding='ascii').strip().split('\n\n'):
    heading, body = section.split('\n', 1)
    name = heading[1:-1]
    if not name.isalnum() or heading != f'[{name}]':
        raise SystemExit('invalid framework heading')
    version = 'C' if name in ('AppKit', 'Foundation') else 'A'
    path = f'/System/Library/Frameworks/{name}.framework/Versions/{version}/{name}'
    if name == 'iconv':
        path = '/usr/lib/libiconv.2.dylib'
    if name == 'objc':
        path = '/usr/lib/libobjc.A.dylib'
        if platform.machine() == 'x86_64':
            body += ' objc_msgSend_stret objc_msgSendSuper_stret objc_msgSendSuper2_stret'
            body += ' objc_msgSend_fpret objc_msgSend_fp2ret class_getMethodImplementation_stret'
    # Darwin RTLD_FIRST (0x100): do not count dependencies as exports. Check
    # addresses only, never call arbitrary functions or read any data symbol.
    lib = ctypes.CDLL(path, mode=os.RTLD_LOCAL | 0x100)
    for symbol in body.split():
        count += 1
        try:
            lib[symbol]
        except AttributeError:
            missing.append(f'{name}: {symbol}')
if missing:
    raise SystemExit('Unresolved system imports:\n' + '\n'.join(missing))
print(f'{platform.machine()}: {count} framework and runtime imports resolved')
