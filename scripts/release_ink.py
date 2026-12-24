"""JustRust release artwork. All drawing is offline, in one ink on white paper."""
from functools import lru_cache
import math
import os
from pathlib import Path
import subprocess
import tempfile
import textwrap

from PIL import Image, ImageDraw, ImageFont

if __package__:
    from . import release_metrics as metrics
else:
    import release_metrics as metrics


ASSETS = Path(__file__).resolve().parents[1] / 'assets/release-visuals'
SIZE = (1280, 720)
FPS = 60
SECONDS = 10
LEFT, RIGHT = 66, 1214
INK, MUTED, RULE = 17, 90, 204
SIDES = ('before', 'after')
WHEEL = {1: 72, 2: 50, 3: 36}


@lru_cache(maxsize=64)
def font(size, bold):
    # Draw type and pen strokes at twice the poster resolution.
    return ImageFont.truetype(str(ASSETS / f'jetbrains-mono-{700 if bold else 400}.ttf'), 2 * size)


def text(page, x, y, copy, size, width, *, bold=False, anchor='lm', color=INK):
    # The Latin font has multiplication signs, but no approximately-equal glyph.
    copy = copy.replace('≈', '~')
    while font(size, bold).getlength(copy) > width * 2:
        size -= 1
        if size < 26:
            raise ValueError('Shorten the label or change units to keep the artwork legible')
    ImageDraw.Draw(page).text((2*x, 2*y), copy, color, font(size, bold), anchor=anchor)


def stroke(pen, x, y, end_x, end_y, color, width=1, seed=0):
    """Small transverse pen variation. Never change a measured endpoint."""
    dx, dy = end_x - x, end_y - y
    length = math.hypot(dx, dy)
    n = max(3, round(length / 19))
    path = []
    for i in range(n + 1):
        t = i / n
        offset = math.sin(seed + i * 4.6) * math.sin(math.pi * t) / max(length, 1)
        path.append((2 * (x + t*dx - dy*offset), 2 * (y + t*dy + dx*offset)))
    pen.line(path, color, width=round(width*2))


def paper():
    page = Image.new('L', tuple(2*d for d in SIZE), 255)
    pen = ImageDraw.Draw(page)
    for shift, ink, thickness in ((-2, 196, 2), (3, 153, 2), (0, 57, 4)):
        pen.rounded_rectangle((44+shift, 44-shift, 2516-shift, 1396+shift), 36,
                              outline=ink, width=thickness)
    return page


def gear(side):
    with Image.open(ASSETS / 'gear.png') as art:
        return art.resize((side, side), Image.Resampling.LANCZOS)


def _wheel(side):
    # The angled illustration suits the header. Roll the front-facing client
    # mark along the tracks so its axis stays fixed during rotation.
    with Image.open(ASSETS.parent / 'justrust-icon.png') as icon:
        mark = icon.crop(icon.getbbox())
        paper = Image.new('L', mark.size, 255)
        paper.paste(mark.convert('L'), mask=mark.getchannel('A'))
    return paper.resize((side, side), Image.Resampling.LANCZOS).point(lambda p: 255 - 2.15 * (255-p))


def _wrap(item, columns):
    # Find the narrowest line length that retains the same line count. This
    # keeps the last word from sitting alone with a large gap beside it.
    wrap = textwrap.TextWrapper(width=columns, break_long_words=False, break_on_hyphens=False)
    lines = wrap.wrap(item)
    while len(lines) > 1 and wrap.width > len(item) // len(lines):
        wrap.width -= 1
        balanced = wrap.wrap(item)
        if len(balanced) > len(lines):
            break
        lines = balanced
    return lines


def _layout(items, width):
    # Keep complete points in priority order. If three are unusually long,
    # give two enough room rather than clipping a sentence or shrinking the type.
    while items:
        for size in range(47 if len(items) == 1 else 39, 26, -1):
            columns = int(width * 2 / font(size, False).getlength('M'))
            lines = [_wrap(item, columns) for item in items]
            height = sum(map(len, lines)) * (size + 10) + (len(lines) - 1) * 32
            if height <= 428 and all(len(line) <= columns for point in lines for line in point):
                return size, lines, height
        items = items[:-1]
    raise ValueError('Add a short, readable highlight to this release')


def update(tag, items):
    """Return an illustrated release and the exact points that fit on the card."""
    page = paper()
    page.paste(gear(570), (155, 300))
    text(page, 220, 495, 'justrust', 55, 335, bold=True, anchor='mm')
    text(page, 220, 555, tag, 34, 335, color=MUTED, anchor='mm')
    pen = ImageDraw.Draw(page)
    start = 436
    text(page, start, 112, 'What changed', 52, 745, bold=True)
    stroke(pen, start, 164, RIGHT, 164, RULE, 1.5)
    size, lines, height = _layout(items, RIGHT - start - 48)
    y = (164 + 650 - height + size + 10) // 2
    for point in lines:
        for delta in (-8, 8):
            stroke(pen, start+3, y+delta, start+15, y, INK, 3, delta)
        for line in point:
            text(page, start+42, y, line, size, RIGHT-start-42)
            y += size+10
        y += 32
    return page.resize(SIZE, Image.Resampling.LANCZOS), items[:len(lines)]


def bar(width, height, best):
    # Clip the hatch inside the bar, including when the result is one pixel wide.
    tile = Image.new('L', (2*width, 2*height), 227 if best else 247)
    pen = ImageDraw.Draw(tile)
    for i in range(-height, width, 11 if best else 15):
        stroke(pen, i, height, i+height, 0, 88 if best else 158, 1.8, i)
        stroke(pen, i+3, height, i+height+2, 0, 172 if best else 205, 1, i+30)
        if best:
            stroke(pen, i, 0, i+height, height, 107, 1.5, i+12)
    pen.rectangle((0, 0, 2*width-1, 2*height-1), outline=INK if best else 117,
                  width=min(2*width, 5 if best else 3))
    return tile


def chart(tag, recipe, *, race=False):
    """Group related measurements and give every row the same zero-based scale."""
    page = paper()
    pen = ImageDraw.Draw(page)
    page.paste(gear(208), (LEFT*2, 88))
    rows = recipe['metrics']
    unit = recipe['unit']
    count = len(rows)
    text(page, 200, 65, 'justrust ' + tag, 32, 485, color=MUTED)
    text(page, RIGHT, 65, metrics.sample(recipe), 29, 515, anchor='rm', color=MUTED)
    text(page, 200, 119, recipe['title'], 46, RIGHT-200, bold=True)
    for y in (170, 608):
        pen.line((46, 2*y, 2514, 2*y), RULE, 3)
    higher = unit in metrics.RATES
    key = ('Higher' if higher else 'Lower') + ' is better'
    if race:
        key = 'Scaled race' if higher else 'Round trip = 1 run'
    text(page, LEFT, 651, recipe['method'], 31, 828, color=MUTED)
    text(page, RIGHT, 651, key, 30, 297, anchor='rm', color=MUTED)

    values = [row[side] for row in rows for side in SIDES]
    label_size, value_size = 38 - 3*count, 46 - 4*count
    gap = WHEEL[count] // 2 + 14 if race else 28
    labels = max(font(label_size, False).getlength(recipe[s]) for s in SIDES)
    numbers = max(font(value_size, True).getlength(metrics.value(v, unit)) for v in values)
    label_width = min(335, math.ceil(labels / 2))
    value_width = min(460, math.ceil(numbers / 2))
    start, end = LEFT + label_width + gap, RIGHT - value_width - gap
    scale = min(values) if higher and race else max(values)
    height = {1: 54, 2: 36, 3: 26}[count]
    lanes = []
    for i, row in enumerate(rows):
        def at(fraction):
            return round(178 + (i + fraction) * 420 / count)

        headline = 50 - 5*count
        text(page, LEFT, at(.17), row['label'], headline, 553, bold=True)
        text(page, RIGHT, at(.17), metrics.multiple(row, unit), headline, 553, bold=True, anchor='rm')
        best_value = (max if higher else min)(row[s] for s in SIDES)
        for side, fraction in zip(SIDES, (.46, .78)):
            y = at(fraction)
            best = row[side] == best_value and row['before'] != row['after']
            ink = INK if best else MUTED
            text(page, LEFT, y, recipe[side], label_size, label_width, color=ink)
            text(page, RIGHT, y, metrics.value(row[side], unit), value_size, value_width,
                 bold=best, color=ink, anchor='rm')
            if race:
                stroke(pen, start, y, end, y, 190, 1, y)
                for tick in range(9):
                    x = start + round(tick * (end-start) / 8)
                    stroke(pen, x, y-6, x, y+6, 147, seed=x)
                # The mark's rim touches a wall at each end of its travel.
                reach = WHEEL[count] // 2 + 2
                for x in (start-reach, end+reach):
                    stroke(pen, x, y-reach, x, y+reach, ink, 4, x)
                duration = scale / row[side] if higher else row[side] / scale
                lanes.append((start, end, y, duration, best))
            else:
                top = 2*y-height
                pen.rectangle((2*start, top, 2*end, top+2*height-1), fill=250, outline=222, width=2)
                width = max(1, round((end-start) * row[side] / scale))
                page.paste(bar(width, height, best), (2*start, top))
    return page.resize(SIZE, Image.Resampling.LANCZOS), lanes


def round_trips(lanes):
    """Seconds per round trip for each lane, all slowed or sped up by one factor."""
    durations = [lane[3] for lane in lanes]
    # Three seconds for the slowest lane, or longer if the fastest would blur.
    slowest = max(3, .25 / min(durations))
    return [slowest * duration for duration in durations]


def bounce(seconds, period):
    """Position from 0 to 1 and direction. Mirror at both walls, without easing."""
    phase = seconds / period % 1
    return 1 - abs(2*phase - 1), 1 if phase < .5 else -1


def race_frames(tag, recipe):
    """Bounce continuously, one round trip per run. Illustrative, not screen footage."""
    base, lanes = chart(tag, recipe, race=True)
    periods = round_trips(lanes)
    side = WHEEL[len(recipe['metrics'])]
    wheel = _wheel(side)
    for frame in range(SECONDS*FPS):
        image = base.copy()
        pen = ImageDraw.Draw(image)
        # Hold the shared start for half a second, then never stop.
        seconds = max(0, frame/FPS - .5)
        for (start, end, y, _, best), period in zip(lanes, periods):
            fraction, direction = bounce(seconds, period)
            distance = fraction * (end-start)
            x = round(start + distance)
            if seconds:
                for dy, length in ((-7, side+22), (7, side+10)):
                    tail = min(max(x - direction*length, start - side//2), end + side//2)
                    pen.line((tail, y+dy, x, y+dy), INK if best else MUTED, 2)
            angle = -360 * distance / (math.pi * side)
            marker = wheel.rotate(angle, resample=Image.Resampling.BICUBIC, fillcolor=255)
            image.paste(marker, (x-side//2, y-side//2))
        yield image


def movie(path, frames):
    # Bound memory to a handful of frames and do not pass GitHub secrets to FFmpeg.
    with tempfile.TemporaryFile(dir=path.parent) as raw:
        for frame in frames:
            raw.write(frame.tobytes())
        raw.seek(0)
        subprocess.run([
            'ffmpeg', '-v', 'error', '-nostdin', '-n', '-f', 'rawvideo', '-pixel_format', 'gray',
            '-video_size', f'{SIZE[0]}x{SIZE[1]}', '-framerate', str(FPS), '-i', 'pipe:0',
            '-map_metadata', '-1', '-an', '-c:v', 'libx264', '-threads', '4', '-preset', 'fast',
            '-crf', '16', '-bf', '0', '-pix_fmt', 'yuv420p', '-bsf:v', 'filter_units=remove_types=6',
            '-fflags', '+bitexact', '-movflags', '+faststart', str(path.absolute()),
        ], stdin=raw, env={'PATH': os.environ.get('PATH', os.defpath)}, check=True, timeout=90)
