"""Trusted source and independent u32 results for Warp's Rust subset."""
from struct import pack

MAX = (1 << 32) - 1


def source(body):
    return f'const fn f(i:u32)->u32{{{body}}}'.encode('ascii')


def stack(depth):
    return 'i+(' * (depth - 1) + 'i' + ')' * (depth - 1)


def swap_halves(x):
    hi, lo = divmod(x, 65536)
    return lo * 65536 + hi


def expressions():
    yield 'i', lambda i: i
    yield '0', lambda i: 0
    yield '4294967295-i', lambda i: MAX - i
    yield 'let mask: u32 = 0xFFFF_ffff_u32; mask-i', lambda i: MAX - i
    yield '(i&0o7_7)<<0b10u32|1u32', lambda i: (i % 64) * 4 + 1
    yield 'i+4_294_966_271u32', lambda i: MAX - 1024 + i
    yield 'i*i+3*i+7', lambda i: i * (i + 3) + 7
    yield 'i*17-i-i*3', lambda i: 13 * i
    yield 'i<<7>>3', lambda i: 16 * i
    yield '(i&1)<<31 | i>>0', lambda i: (i % 2) * 2147483648 + i
    yield '(2147483648^i)>>31', lambda i: 1
    yield '!!!i>>1', lambda i: (MAX - i) // 2
    yield 'i^170&i*3+5<<1|36', lambda i: (i ^ (170 & (6 * i + 10))) | 36
    yield 'let a=i+3;let i=a*i;let a=i+a;a-i', lambda i: i + 3
    yield 'let a=i*5;\nlet a1=a+7;\tlet a=a1^a;a1+a', lambda i: (5*i+7) + ((5*i+7) ^ (5*i))
    for m, b in ((17, 5), (65537, 2147483648), (4194303, 1023)):
        body = f'let x=i*{m}+{b};(x&65535)<<16|x>>16'
        yield body, lambda i, m=m, b=b: swap_halves(m * i + b)
    yield 'let i=i+1;' * 31 + 'i', lambda i: i + 31
    yield stack(16), lambda i: 16 * i
    yield '!(' + 'i+' * 95 + 'i)', lambda i: MAX - 96 * i  # 192 ops
    yield '!(' + '1*' * 95 + '1)', lambda i: MAX - 1  # 1168 bytes of x86
    body = 'let _id123456789012=i;_id123456789012^4294967295'
    yield body.rjust(1024 - len(source(''))), lambda i: MAX - i


def valid(n):
    for body, result in expressions():
        yield source(body), b''.join(pack('<I', result(i)) for i in range(n))
    # Cross every 64-lane boundary with names, punctuation, short and long
    # numbers. Each job has a different table, even at the same input.
    for pad in range(64):
        body = f'let field_123456789:u32=i+{pad:02};\n(field_123456789<<1)^0xAB_CD_EFu32'
        yield b' ' * pad + source(body), b''.join(pack('<I', 2*(i+pad) ^ 0xabcdef) for i in range(n))


def invalid():
    yield b''
    yield b'fn f(i:u32)->u32{i}'
    yield b'const fn if(i:u32)->u32{i}'
    yield b'const fn f(self:u32)->u32{0}'
    yield b'const fn f(i:i32)->u32{0}'
    yield b'const fn f(i:u32,j:u32)->u32{i+j}'
    yield source('i')[:-1]
    yield source('i') + b'i'
    yield source('i').ljust(1025)
    for name in ('_', 'as', 'gen', 'Self', 'async', 'return', 'virtual', 'continue', 'a' * 16):
        yield source(f'let {name}=i;{name}')
    for body in ('', 'i;', 'i+', 'i i', '(i', 'i)', '()', '-i', 'i/2', 'i%2', 'i&&i',
                 'let a=i a', 'let a=;a', 'let a=i;', 'let a=a+1;a', 'j', 'i+1u64', '0xffi32',
                 '0x', '0b2', '0o8', '0x_u32', '0b__', '1u32u32', '1_u8', '0x1_0000_0000',
                 '4_294_967_296u32', 'let x:u64=i;i', 'let x:=1;i', '1_2abc', '7i',
                 '4294967296', 'let i=i+1;' * 32 + 'i', stack(17), 'i+' * 96 + 'i',
                 '4294967295+1', 'i-1', 'i<<32', 'i>>32', 'let dead=63-i;i',
                 # These first fail at input 64, including an intermediate overflow.
                 'i+4294967232', '63-i', 'i*67108864', 'let x=i+4294967232;x&255'):
        yield source(body)
