"""Ink illustrations for JustRust feature notes. No terminal or build capture.

Draw the page once per scene and animate only the small drawing. Times are
editorial, never a measurement. Use release_ink.race_frames for benchmarks.
"""
from functools import lru_cache
import math

from PIL import Image, ImageDraw

if __package__:
    from . import release_ink as ink
    from .release_metrics import EXAMPLES
else:
    import release_ink as ink
    from release_metrics import EXAMPLES


# As in release_ink, work at double resolution, in logical pixel coordinates.
ART = (464, 360)
BLACK = ink.INK


def _xy(*points):
    return tuple(round(2 * p) for p in points)


@lru_cache(maxsize=1)
def _grid():
    grid = Image.new('L', _xy(*ART), 255)
    pen = ImageDraw.Draw(grid)
    for x in range(12, 460, 22):
        for y in range(15, 350, 22):
            pen.ellipse(_xy(x-1, y-1, x+1, y+1), 208)
    return grid


@lru_cache(maxsize=6)
def _wheel(size):
    return ink._wheel(size * 2)


def _spin(image, x, y, size, angle):
    mark = _wheel(size).rotate(angle, Image.Resampling.BICUBIC, fillcolor=255)
    image.paste(mark, _xy(x-size/2, y-size/2))


def _plate(pen, rect, radius=12, depth=10):
    """A raised plate with a hatched edge, like the gear on the letterhead."""
    x, y, r, b = rect
    pen.rounded_rectangle(_xy(x+depth, y+depth, r+depth, b+depth), 2*radius, BLACK)
    for a in range(x+radius, r-radius+depth, 6):
        pen.line(_xy(a, b+depth-2, a+depth-2, b), 210, 2)
    for a in range(y+radius, b-radius+depth, 6):
        pen.line(_xy(r, a+depth-2, r+depth-2, a), 210, 2)
    pen.rounded_rectangle(_xy(*rect), 2*radius, 255, BLACK, 8)


def _log(image, pen, art, t):
    # No actual build log: the lines and lens are drawn from scratch.
    _plate(pen, (89, 28, 322, 315), radius=10)
    pen.rounded_rectangle(_xy(114, 56, 171, 70), 5, BLACK)
    for i, width in enumerate((138, 173, 86, 156, 129, 160, 158, 116)):
        y = 100 + 26*i
        pen.ellipse(_xy(115, y-4, 123, y+4), BLACK)
        ink.stroke(pen, 141, y, 141+width-17, y, 83 if i % 3 else 154, 5, i)
    x = 254 + 36 * math.sin(t*1.7)
    y = 164 + 36 * math.sin(t*2.3)
    for color, size, start, end in ((BLACK, 26, 49, 113), (255, 4, 65, 108)):
        pen.line(_xy(x+start, y+start, x+end, y+end), color, 2*size)
    for r, color in ((88, BLACK), (82, 255), (77, BLACK), (74, 250)):
        pen.ellipse(_xy(x-r, y-r, x+r, y+r), color)
    pen.arc(_xy(x-65, y-65, x+65, y+65), 200, 257, 142, 7)
    pen.arc(_xy(x-65, y-65, x+65, y+65), 32, 68, 166, 4)
    symbol = {'search': '?', 'header': '.h', 'linker': 'ld'}[art]
    ink.text(image, x, y, symbol, 84, 117, bold=True, anchor='mm')
    for angle in (-58, -38, -18):
        a = math.radians(angle)
        length = 125 + 7*math.sin(4*t)
        ink.stroke(pen, x+99*math.cos(a), y+99*math.sin(a),
                   x+length*math.cos(a), y+length*math.sin(a), BLACK, 4)


def _wave(pen, x, y, n, t):
    # Decorative audio wave, not a volume reading or a recording.
    for i in range(-n, n+1):
        strength = (1 - (abs(i) / n)**2) * (.35 + .65 * math.sin(i*.28 - t*3.6)**2)
        h = 5 + strength * (37 + 27 * math.sin(i*.92 + t*2.4))
        p = x + i*14
        pen.rounded_rectangle(_xy(p-4, y-h, p+4, y+h), 8, BLACK)


def _microphone(pen, t):
    for x in (66, 398):
        _wave(pen, x, 161, 4, t + x)
    pen.rounded_rectangle(_xy(223, 252, 241, 319), 12, BLACK)
    pen.rounded_rectangle(_xy(163, 309, 301, 325), 16, BLACK)
    pen.arc(_xy(132, 66, 332, 266), 0, 180, BLACK, 23)
    for x in (138, 326):
        pen.rounded_rectangle(_xy(x-6, 142, x+6, 170), 12, BLACK)
    _plate(pen, (164, 26, 296, 227), radius=65, depth=8)
    for i in range(6):
        y = 77 + 18*i
        for x in (164, 261):
            pen.rounded_rectangle(_xy(x, y, x+35, y+7), 6, BLACK)
    for x in (220, 230, 240):
        pen.rounded_rectangle(_xy(x-2, 47, x+2, 70), 4, BLACK)
    pen.arc(_xy(179, 108, 281, 211), 25, 110, 115, 5)


def _chip(image, pen, t):
    for i in range(-3, 4):
        a = 180 + 24*i
        pen.line(_xy(98, a, 370, a), BLACK, 15)
        pen.line(_xy(232+24*i, 45, 232+24*i, 315), BLACK, 15)
        for sign in (-1, 1):
            end = 208 - 14*(abs(i) % 3)
            pen.line(_xy(232+sign*134, a, 232+sign*end, a), 145, 3)
            x = 232 + sign*(134 + ((t*.8 + i*.24) % 1)*(end-134))
            pen.ellipse(_xy(x-5, a-5, x+5, a+5), BLACK)
    _plate(pen, (122, 70, 342, 290))
    pen.rounded_rectangle(_xy(138, 86, 326, 274), 16, outline=118, width=4)
    _spin(image, 232, 180, 159, -45*t)


def _laptop(pen, t):
    _plate(pen, (55, 48, 409, 281), radius=16, depth=8)
    pen.rounded_rectangle(_xy(71, 69, 393, 265), 8, 255, BLACK, 5)
    pen.ellipse(_xy(229, 56, 235, 62), BLACK)
    _wave(pen, 232, 166, 10, t)
    pen.polygon(_xy(55, 280, 409, 280, 448, 311, 16, 311), 241, BLACK, 7)
    pen.rounded_rectangle(_xy(16, 307, 448, 320), 10, BLACK)
    pen.rounded_rectangle(_xy(190, 287, 274, 295), 8, BLACK)


def illustration(art, t):
    image = _grid().copy()
    pen = ImageDraw.Draw(image)
    if art == 'microphone':
        _microphone(pen, t)
    elif art == 'chip':
        _chip(image, pen, t)
    elif art == 'laptop':
        _laptop(pen, t)
    elif art == 'gear':
        for radius in (151, 167):
            pen.arc(_xy(232-radius, 180-radius, 232+radius, 180+radius),
                    18*t, 18*t+250, 142, 3)
        _spin(image, 232, 180, 257, -21*t)
    else:
        _log(image, pen, art, t)
    return image.resize(ART, Image.Resampling.LANCZOS)


def _page(tag, section):
    page = ink.paper()
    page.paste(ink.gear(136), _xy(65, 47))
    ink.text(page, 152, 80, 'justrust', 40, 200, bold=True)
    ink.text(page, 377, 82, tag, 33, 300, color=ink.MUTED)
    ink.text(page, ink.RIGHT, 82, section, 32, 515, anchor='rm', color=ink.MUTED)
    ink.stroke(ImageDraw.Draw(page), ink.LEFT, 136, ink.RIGHT, 136, ink.RULE, 1.5)
    return page


def _story_page(tag, title, scene):
    page = _page(tag, title)
    for key, y, size, line_height in (('headline', 256, 74, 82), ('detail', 413, 37, 48)):
        lines = scene[key].split('\n')
        size = min(size, int(650 / (.61 * max(map(len, lines)))))
        for i, line in enumerate(lines):
            dy = (i - (len(lines)-1)/2) * line_height
            ink.text(page, 72, y+dy, line, size, 650, bold=key == 'headline',
                     color=BLACK if key == 'headline' else 58)
    pen = ImageDraw.Draw(page)
    pen.rounded_rectangle(_xy(65, 520, 1215, 657), 28, BLACK)
    label, *lines = EXAMPLES[scene['example']]
    if label == '$':
        y = 586 if len(lines) == 1 else 561
        ink.text(page, 96, y, label, 39, 40, bold=True, color=190)
        for i, line in enumerate(lines):
            ink.text(page, 141, y+51*i, line, 48 if len(lines) == 1 else 37, 1045, color=255)
    else:
        ink.text(page, 99, 554, label, 28, 1000, color=192)
        ink.text(page, 99, 609, lines[0], 43, 1080, color=255)
    return page.resize(ink.SIZE, Image.Resampling.LANCZOS)


def _note_page(tag, item, index, count):
    page = _page(tag, 'What changed')
    size, [lines], height = ink._layout([item], 688)
    y = 387 - height/2 + (size+10)/2
    for line in lines:
        ink.text(page, 72, y, line, size, 688, bold=True)
        y += size+10
    if count > 1:
        ink.text(page, 72, 638, f'{index+1:02} / {count:02}', 32, 200, color=ink.MUTED)
    return page.resize(ink.SIZE, Image.Resampling.LANCZOS)


def poster(tag, recipe):
    scene = recipe['poster']
    page = _story_page(tag, recipe['title'], scene)
    page.paste(illustration(scene['art'], 0), (749, 148))
    return page


def frames(tag, recipe, items):
    """A ten-second illustrated sequence. Plain highlights never supply diagram labels."""
    if recipe:
        pages = [(_story_page(tag, recipe['title'], step), step['art']) for step in recipe['scenes']]
        origin = (749, 148)
    else:
        pages = [(_note_page(tag, point, i, len(items)), 'gear') for i, point in enumerate(items)]
        origin = (765, 207)
    total = ink.SECONDS * ink.FPS
    per_page = total // len(pages)
    transition = round(.26 * ink.FPS)
    for frame in range(total):
        index, step = divmod(frame, per_page)
        page, art = pages[index]
        image = page.copy()
        image.paste(illustration(art, frame / ink.FPS), origin)
        if index + 1 < len(pages) and step >= per_page - transition:
            # Turn just the content area. The masthead and the time rule stay put.
            f = (step - per_page + transition + 1) / transition
            x = 43 + round((1 - f*f*(3-2*f)) * 1194)
            next_page, next_art = pages[index + 1]
            incoming = next_page.copy()
            incoming.paste(illustration(next_art, frame / ink.FPS), origin)
            area = (x, 145, 1237, 670)
            image.paste(incoming.crop(area), area)
            ImageDraw.Draw(image).line((x, 148, x, 659), 128, 2)
        end = ink.LEFT + round((ink.RIGHT-ink.LEFT) * (frame+1)/total)
        ImageDraw.Draw(image).line((ink.LEFT, 136, end, 136), BLACK, 4)
        yield image
