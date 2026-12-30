"""In-jail OpenCL driver. Rust source is only ever uploaded as data."""
from pathlib import Path
from statistics import median
from tempfile import TemporaryFile
import mmap
import struct
import subprocess as sp
import sys
from time import perf_counter_ns as clock

if (Path(__file__) != Path('/lab/drive.py') or not sys.flags.isolated
        or 'NoNewPrivs:\t1\n' not in Path('/proc/self/status').read_text()
        or Path('/home').exists() or Path('/dev/dri/card0').exists()
        or any(not line.lstrip().startswith('lo:') for line in
               Path('/proc/self/net/dev').read_text().splitlines()[2:])):
    sys.exit('use the isolated hardware runner')
sys.path.extend(['/packages', '/lab'])
import numpy as np
import pyopencl as cl
import cases

TILE = 1024
LANES = 64
PREFIX = 2048
ERRORS = ['ok', 'unsupported Rust const fn or source limit', 'register pressure or invalid IR',
          'invalid x86 frame', 'overflow in constant evaluation', 'incomplete table']


def device():
    for p in cl.get_platforms():
        for d in p.get_devices(cl.device_type.GPU):
            if d.vendor_id == 0x8086 and d.available and d.compiler_available and d.endian_little:
                print(f'{d.name} OpenCL {d.driver_version}', file=sys.stderr)
                return d
    raise RuntimeError('no Intel hardware OpenCL device')


class Engine:
    def __init__(self):
        start = clock()
        self.ctx = cl.Context([device()])
        self.q = cl.CommandQueue(self.ctx, properties=cl.command_queue_properties.PROFILING_ENABLE)
        code = Path('/lab/compiler.cl').read_text()
        for header in ('front.h', 'regs.h', 'native.h', 'slice.h'):
            path = Path('/' if header == 'slice.h' else '/lab') / header
            code = code.replace(f'#include "{header}"', path.read_text())
        prog = cl.Program(self.ctx, code).build(options=['-cl-std=CL1.2'])
        self.compile = cl.Kernel(prog, 'compile_batch')
        self.setup_ns = clock() - start


class Batch:
    def __init__(self, engine, sources, width, fuel=None, quantum=256):
        self.e = engine
        self.jobs, self.width = len(sources), width
        if not (1 <= self.jobs <= 1024 and 1 <= width <= 262144 and self.jobs*width <= 1048576):
            raise ValueError('invalid Warp batch size')
        self.tiles = (width + TILE - 1) // TILE
        self.groups = self.jobs * self.tiles
        self.stride = PREFIX + 4*width
        self.quantum = quantum
        self.fuel = width if fuel is None else fuel
        # Explicit lengths let the kernel reject oversize requests before
        # touching the payload. The source is never a CL string or an option.
        self.request = b''.join(struct.pack('<III1024s', len(s), self.fuel, quantum, s) for s in sources)
        self.reply = np.empty(16*self.groups + self.jobs*self.stride, np.uint8)
        self.src = cl.Buffer(engine.ctx, cl.mem_flags.READ_ONLY, len(self.request))
        self.dst = cl.Buffer(engine.ctx, cl.mem_flags.WRITE_ONLY, self.reply.size)

    def poison(self):
        # Poison between trials so an incomplete kernel cannot reuse a valid
        # image. This test-only fill is outside the compiler timings.
        cl.enqueue_fill_buffer(self.e.q, self.dst, np.uint8(0xa5), 0, self.reply.size).wait()

    def gpu(self):
        begin = clock()
        cl.enqueue_copy(self.e.q, self.src, self.request, is_blocking=True)
        placed = clock()
        event = self.e.compile(self.e.q, (LANES*self.groups,), (LANES,), self.src,
                               np.uint32(self.width), np.uint32(TILE), self.dst)
        event.wait()
        done = clock()
        cl.enqueue_copy(self.e.q, self.reply, self.dst, is_blocking=True)
        copied = clock()
        self.times = dict(device=event.profile.end-event.profile.start,
                          resident=done-placed, transfers_included=copied-begin)
        self.status = self.reply[:16*self.groups].view('<u4').reshape(-1, 4)
        self.objects = memoryview(self.reply)[16*self.groups:]

    def complete(self):
        # The status of *every* workgroup is required, including partial tails.
        failed = np.flatnonzero(self.status[:, 0])
        if len(failed):
            i = failed[0]
            error = self.status[i, 0]
            reason = ERRORS[error] if error < len(ERRORS) else 'invalid compiler status'
            raise ValueError(f'group {i}: {reason}')
        counts = np.minimum(TILE, self.width - TILE*np.arange(self.tiles))
        states = self.status.reshape(self.jobs, self.tiles, 4)
        if (not self.quantum or np.any(states[:, :, 1] != counts) or np.any(states[:, :, 2])
                or np.any(states[:, :, 3] != (counts + self.quantum - 1) // self.quantum)):
            raise ValueError('inconsistent workgroup accounting')

    def reference(self, team, *, dispatch=False):
        # No candidate bytes, tokens, names or offsets are sent to this process.
        # Anonymous files live on the jail's private, bounded tmpfs. The CPU
        # can start immediately, without waiting for any OpenCL result.
        with TemporaryFile() as src, TemporaryFile() as dst:
            src.write(struct.pack('<II', self.width, team))
            src.write(self.request)
            src.seek(0)
            with sp.Popen(['/jr-gpu', 'warp-reference'], stdin=src, stdout=dst,
                          stderr=sp.PIPE) as cpu:
                try:
                    if dispatch:
                        self.gpu()
                        self.complete()
                    cpu.communicate(timeout=5)
                except BaseException:
                    cpu.kill()
                    raise
                if cpu.returncode:
                    raise ValueError('CPU reference refused the batch')
            if dst.seek(0, 2) != 8 + len(self.objects):
                raise ValueError('invalid reference size')
            # Compare every word including ELF metadata and padding. Object
            # sizes are multiples of four, even for odd-sized tables.
            with mmap.mmap(dst.fileno(), 0, access=mmap.ACCESS_READ) as control:
                if not np.array_equal(np.frombuffer(control, '<u4', offset=8),
                                      np.frombuffer(self.objects, '<u4')):
                    raise ValueError('Warp object mismatch, refusing output')
                return struct.unpack_from('<Q', control)[0]

    def checked(self):
        self.poison()
        begin = clock()
        self.reference(4, dispatch=True)
        self.times['checked_wall'] = clock() - begin
        return self.objects


def palette():
    # The existing example's unchanged const fn, not its surrounding program.
    sample = Path('/palette.rs').read_bytes()
    start = sample.index(b'const fn color(')
    return sample[start:sample.index(b'\n}', start) + 2]


def verify(engine):
    valid = list(cases.valid(1025))
    trial = Batch(engine, [s for s, _ in valid], 1025, quantum=79)
    data = trial.checked()
    for i, (_, table) in enumerate(valid):
        if data[i*trial.stride + PREFIX:(i+1)*trial.stride] != table:
            raise ValueError(f'wrong table in case {i}')
    # A single changed byte, even in the final tile, must close the output gate.
    for offset in (0, 768, -1):
        data[offset] ^= 1
        try:
            trial.reference(1)
        except ValueError as error:
            if 'object mismatch' not in str(error):
                raise
        else:
            raise RuntimeError('changed object accepted')
        data[offset] ^= 1
    # Even a complete GPU result is unusable if the independent compiler
    # fails. Request an unsupported CPU worker count to force this branch.
    try:
        trial.reference(0, dispatch=True)
    except ValueError as error:
        if 'CPU reference refused' not in str(error):
            raise
    else:
        raise RuntimeError('accepted missing CPU reference')
    invalid = list(cases.invalid())
    bad = Batch(engine, invalid, 65)
    bad.gpu()
    for i, (status, *_) in enumerate(bad.status):
        if status not in (1, 2, 4):
            raise RuntimeError(f'bad rejection for {invalid[i]!r}: {status}')
    # Nine nonliteral results needed at once must not alias eight registers.
    names = [f'a{i}' for i in range(9)]
    prefix = ''.join(f'let {name}=i+{j};' for j, name in enumerate(names))
    pressure = Batch(engine, [cases.source(prefix + '+'.join(names))], 65)
    pressure.gpu()
    if pressure.status[0, 0] != 2:
        raise RuntimeError('excessive register pressure was not refused')
    # A late failure cannot be hidden by tile 0's valid ELF prefix.
    for expr, fuel, error in [('1023-i', 1025, 4), ('i', 1024, 5)]:
        tail = Batch(engine, [cases.source(expr)], 1025, fuel=fuel)
        tail.gpu()
        if list(tail.status[:, 0]) != [0, error]:
            raise RuntimeError('failed to isolate tail error')
        try:
            tail.complete()
        except ValueError:
            pass
        else:
            raise RuntimeError('accepted partial table')
    for fuel, quantum, expected in [(0, 64, (5,0,0,0)), (33, 16, (5,33,0,3)),
                                    (65, 0, (5,0,65,0)), (65, 1, (0,65,0,65))]:
        trial = Batch(engine, [cases.source('i')], 65, fuel, quantum)
        trial.gpu()
        if tuple(trial.status[0]) != expected:
            raise RuntimeError('wrong Form grant or debit')
    cube = Batch(engine, [palette()], 262144).checked()
    print(f'{len(valid)} independent tables matched, {len(invalid)} inputs rejected, '
          f'fuel and mutation checks passed, full palette: {len(cube)} identical object bytes')


def bench(engine):
    print(f'OpenCL setup_us={engine.setup_ns/1000:.2f} (excludes process and Form setup)')
    # The final workload minimizes table evaluation, retaining the full
    # source, object and x86 work for each of 1024 different functions.
    for jobs, width in [(1, 4096), (1, 65536), (1, 262144), (256, 1024), (1024, 256), (1024, 1)]:
        # Vary real instructions and names, not just whitespace or object slots.
        src = palette()
        sources = [src] if jobs == 1 else [
            src.replace(b'color', f'c{i}'.encode()).replace(b'77 * r', f'{77+i} * r'.encode())
            for i in range(jobs)]
        batch = Batch(engine, sources, width)
        samples = []
        for i in range(11):
            # Standalone timings must not include contention from the other
            # compiler. Validate this extra GPU run against all three teams.
            batch.poison()
            batch.gpu()
            batch.complete()
            times = batch.times
            teams = (1, 4, 16)
            for team in teams[i%3:] + teams[:i%3]:
                times[f'cpu{team}'] = batch.reference(team)
            batch.checked()
            times['checked_wall'] = batch.times['checked_wall']
            if i >= 2:
                samples.append(times)
        print(f'jobs={jobs} entries_each={width} groups={batch.groups} n=9 us (median/min/max)')
        for path in ('device', 'resident', 'transfers_included', 'cpu1', 'cpu4', 'cpu16', 'checked_wall'):
            ts = [s[path]/1000 for s in samples]
            print(f'  {path}: {median(ts):.2f}/{min(ts):.2f}/{max(ts):.2f}')


def main():
    match sys.argv[1:]:
        case ['warp-build' | 'warp-batch' as mode, count]:
            if sys.stdout.isatty():
                raise ValueError('redirect output to a new object file')
            # A NUL separator is transport framing, not Rust tokenization.
            # Write nothing until *all* independent objects agree byte-for-byte.
            if mode == 'warp-batch':
                raw = sys.stdin.buffer.read(1024*1025 + 1)
                sources = raw.removesuffix(b'\0').split(b'\0', 1024)
            else:
                sources = [sys.stdin.buffer.read(1025)]
            if len(sources) > 1024 or any(not 0 < len(src) <= 1024 for src in sources):
                raise ValueError('expected up to 1024 const functions of 1..1024 bytes each')
            image = Batch(Engine(), sources, int(count)).checked()
            sys.stdout.buffer.write(image)
        case ['warp-verify']:
            verify(Engine())
        case ['warp-bench']:
            bench(Engine())
        case _:
            raise ValueError('unknown Warp mode')


if __name__ == '__main__':
    try:
        main()
    except (ValueError, sp.SubprocessError) as error:
        sys.exit(f'Warp: {error}')
