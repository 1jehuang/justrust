#!/usr/bin/env python3
"""Preview the JustRust release card offline. Never publish, tag or post a message."""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import subprocess
import tempfile

if __package__:
    from . import post_discord_release as discord
    from .release_metrics import load_recipe, multiple, value
else:
    import post_discord_release as discord
    from release_metrics import load_recipe, multiple, value


REPO = '1jehuang/justrust'
POSTER = 'justrust-update.png'
MOVIE = 'justrust-update.mp4'


def highlights(notes: str) -> list[str]:
    """Pick complete, plain-text highlights. Never parse release prose as benchmark data."""
    notes = discord.release_notes_for_discord(notes)
    # Prefer the actual list over a preamble or installation instructions. Keep
    # indented continuations together so we never drop part of a qualification.
    bullets, prose = [], []
    fenced = False
    for line in notes.splitlines():
        if line.lstrip().startswith(('```', '~~~')):
            fenced = not fenced
        elif not fenced:
            if match := re.fullmatch(r'[-*•]\s+(.+)', line.strip()):
                bullets.append(match[1])
            elif line[:1].isspace() and bullets:
                bullets[-1] += ' ' + line.strip()
            else:
                prose.append(line.strip())

    items = []
    for line in bullets or prose:
        # GitHub's generated PR attribution is not part of the change itself.
        point = re.sub(rf' by @[\w-]+ in https://github\.com/{REPO}/pull/[0-9]+$', '', line)
        point = ' '.join(point.replace('`', '').split())
        if (not 1 <= len(point) <= 115 or point in items
                or not re.fullmatch(r"(?:--)?[a-zA-Z0-9][a-zA-Z0-9 ',.:_+()&%?!·’/\-]*", point)
                or re.search(r'\b(?:sk-|Bearer |www\.|gh[pousr]_|github_pat_)|://|\.\./|\S{38,}', point, re.I)
                or re.search(r'\d *(?:x\b|times\b|%)', point, re.I)
                or re.match(r'release (?:justrust )?v?\d+\.', point, re.I)):
            continue
        items.append(point)
        if len(items) == 3:
            break
    if not items:
        raise ValueError('Add a short plain-text Highlights section to the release')
    return items


def caption(recipe: dict) -> str:
    unit = recipe['unit']
    rows = [f"{row['label']}: {value(row['before'], unit)} to {value(row['after'], unit)} "
            f"({multiple(row, unit)})." for row in recipe['metrics']]
    runs = recipe['runs']
    sample = '1 run' if runs == 1 else f"{recipe['statistic']} of {runs} runs"
    return (f"{recipe['title']}. {recipe['before']} vs {recipe['after']}. "
            f"{' '.join(rows)} {recipe['method']} · {sample} per side.")


def markdown(tag: str, recipe: dict | None, items: list[str]) -> str:
    root = f'https://github.com/{REPO}'
    base = f'{root}/releases/download/{tag}'
    alt = caption(recipe) if recipe else 'What changed: ' + ' · '.join(items)
    lines = ['<!-- justrust-visual:start -->', f'![justrust {tag}. {alt}]({base}/{POSTER})']
    if recipe:
        evidence = recipe['evidence']
        links = [f'[Measurements at `{evidence[:9]}`]({root}/commit/{evidence})']
        if recipe['graphic'] == 'race':
            links.insert(0, f'[Watch the scaled race (5 s, MP4)]({base}/{MOVIE})')
        lines.extend(['', ' · '.join(links)])
    return '\n'.join([*lines, '<!-- justrust-visual:end -->', ''])


def render(tag: str, output: Path, recipe: dict | None, items: list[str], *, check=False) -> str:
    # Pillow and FFmpeg are only rendering dependencies. Notifications never need them.
    if __package__:
        from . import release_ink as ink
    else:
        import release_ink as ink

    if any(p.is_symlink() for p in (output, *output.parents)):
        raise ValueError('Use a review directory without symlinks')
    if not check:
        if output.exists():
            raise ValueError('Choose a fresh output directory, or use --check')
        output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=None if check else output.parent) as tmp:
        stage = Path(tmp) / 'review'
        stage.mkdir()
        if recipe:
            poster, _ = ink.chart(tag, recipe)
        else:
            poster, items = ink.update(tag, items)
        poster.save(stage / POSTER)
        if recipe and recipe['graphic'] == 'race':
            ink.movie(stage / MOVIE, ink.race_frames(tag, recipe, poster))
        (stage / 'release.md').write_text(markdown(tag, recipe, items), encoding='utf-8')
        if check:
            if (not output.is_dir() or {p.name for p in output.iterdir()} != {p.name for p in stage.iterdir()}
                    or any(p.is_symlink() or not p.is_file() or p.read_bytes() != (stage / p.name).read_bytes()
                           for p in output.iterdir())):
                raise ValueError('Release files differ from the reproduced preview')
        else:
            stage.rename(output)
    return caption(recipe) if recipe else '\n'.join(items)


def render_release(tag: str, output: Path, release: dict, token: str) -> None:
    """Render from a verified public release using the same highlights as its announcement."""
    recipe = load_recipe(tag)
    items = []
    if not recipe:
        body = discord.release_body(repository=REPO, tag=tag, release=release, token=token)
        items = highlights(body)
    render(tag, output, recipe, items)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('--tag', required=True, help='stable client version, e.g. v0.1.133')
    parser.add_argument('--output', type=Path, required=True, help='fresh review directory')
    parser.add_argument('--highlights', type=Path, help='plain text release notes when there is no measured recipe')
    parser.add_argument('--check', action='store_true', help='reproduce and compare without writing to the review')
    args = parser.parse_args(argv)
    try:
        recipe = load_recipe(args.tag)
        if not recipe and not args.highlights:
            parser.error('No measurement for this tag. Give --highlights FILE to preview its illustrated notes.')
        if recipe and args.highlights:
            parser.error('A measured tag uses its reviewed recipe, not --highlights')
        items = [] if recipe else highlights(args.highlights.read_text(encoding='utf-8'))
        description = render(args.tag, args.output, recipe, items, check=args.check)
        print('Verified' if args.check else 'Rendered', args.output)
        print(description)
    except (ImportError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.error(str(error))


if __name__ == '__main__':
    main()
