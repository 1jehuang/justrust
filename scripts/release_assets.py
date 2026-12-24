"""Stable release identity and asset checks shared by the publisher and notifier.

Stdlib only. Never follow a URL from the release or accept a path from its text.
"""
from __future__ import annotations

import hashlib
from pathlib import Path
import re
from typing import NamedTuple


REPOSITORY = '1jehuang/justrust'
API = f'https://api.github.com/repos/{REPOSITORY}'
WEB = f'https://github.com/{REPOSITORY}/releases'
STABLE_TAG = re.compile(r'v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}')
PNG, MP4 = 'justrust-update.png', 'justrust-update.mp4'
MAX_BYTES = 8 * 1024 * 1024
VISUAL = '<!-- justrust-visual:'
BLOCK = re.compile(r'<!-- justrust-visual:start -->.*?<!-- justrust-visual:end -->', re.DOTALL)


def public_release(tag: str, release: dict) -> bool:
    return (
        isinstance(tag, str) and len(tag) <= 250 and STABLE_TAG.fullmatch(tag) is not None
        and isinstance(release, dict) and type(release.get('id')) is int and release['id'] > 0
        and release.get('url') == f"{API}/releases/{release['id']}"
        and release.get('html_url') == f'{WEB}/tag/{tag}' and release.get('tag_name') == tag
        and release.get('draft') is False and release.get('prerelease') is False
        and isinstance(release.get('published_at'), str) and bool(release['published_at'].strip())
        and 'body' in release and (release['body'] is None or isinstance(release['body'], str))
    )


def rendered_files(output: Path) -> tuple[str, dict[str, bytes]]:
    if any(p.is_symlink() for p in (output, *output.parents)):
        raise RuntimeError('Invalid visual directory')
    markdown = output / 'release.md'
    if markdown.is_symlink() or not markdown.is_file() or markdown.stat().st_size > 4096:
        raise RuntimeError('Missing rendered release block')
    block = markdown.read_text(encoding='utf-8').strip()
    if not BLOCK.fullmatch(block) or block.count(VISUAL) != 2 or '<!-- justrust-discord-' in block:
        raise RuntimeError('Expected one complete release visual block')
    files = {}
    for name in (PNG, MP4):
        path = output / name
        if name == MP4 and not path.exists() and not path.is_symlink():
            continue
        if path.is_symlink() or not path.is_file() or not 0 < path.stat().st_size <= MAX_BYTES:
            raise RuntimeError(f'Invalid rendered asset: {name}')
        files[name] = path.read_bytes()
    return block, files


def uploaded(release: dict) -> dict[str, str]:
    """Return only unambiguous, completed uploads at the canonical tag URLs."""
    if not isinstance(release.get('assets'), list):
        raise RuntimeError('Missing release assets')
    digests = {}
    for asset in release['assets']:
        if not isinstance(asset, dict) or not isinstance(asset.get('name'), str):
            raise RuntimeError('Invalid release asset metadata')
        name = asset['name']
        if name not in (PNG, MP4):
            continue
        digest = asset.get('digest')
        if (name in digests or asset.get('state') != 'uploaded'
                or type(asset.get('size')) is not int or not 0 < asset['size'] <= MAX_BYTES
                or not isinstance(digest, str) or not re.fullmatch(r'sha256:[0-9a-f]{64}', digest)
                or asset.get('browser_download_url') != f"{WEB}/download/{release['tag_name']}/{name}"):
            raise RuntimeError(f'Conflicting or unverified release asset: {name}')
        digests[name] = digest
    return digests


def missing_assets(digests: dict[str, str], files: dict[str, bytes]) -> list[str]:
    for name, digest in digests.items():
        if name not in files or digest != 'sha256:' + hashlib.sha256(files[name]).hexdigest():
            raise RuntimeError(f'Conflicting or unverified release asset: {name}')
    return [name for name in files if name not in digests]


class Attachment(NamedTuple):
    name: str
    description: str
    data: bytes

    def metadata(self):
        return {'id': 0, 'filename': self.name, 'description': self.description}


def discord_media(repository: str, tag: str, release: dict, directory: str | None) -> dict:
    """Send one full-size native clip or still. Already published media can also be linked."""
    if repository != REPOSITORY or not public_release(tag, release):
        return {}
    body = (release['body'] or '').replace('\r\n', '\n')
    match = BLOCK.search(body)
    if not match or body.count(VISUAL) != 2:
        return {}
    block = match[0]
    digests = uploaded(release)
    base = f'{WEB}/download/{tag}'
    poster = f'{base}/{PNG}'
    movie = f'{base}/{MP4}'
    alt = re.search(rf'^!\[(justrust {re.escape(tag)}\. [^\[\]\r\n<>@]+)\]\({re.escape(poster)}\)$', block, re.M)
    if (not alt or len(alt[1]) > 900 or PNG not in digests
            or (MP4 in digests) != (f']({movie})' in block)):
        return {}
    if directory and Path(directory).exists():
        local, files = rendered_files(Path(directory))
        if block != local or missing_assets(digests, files):
            raise RuntimeError('Release visuals changed before the announcement')
        name = MP4 if MP4 in files else PNG
        description = ('Scaled race (10 s). ' if name == MP4 else '') + alt[1]
        return {'attachment': Attachment(name, description, files[name])}
    # A read-only preview or a resumed announcement has no local render. Do
    # not fetch binaries with credentials or forward any URL from release prose.
    card = {'image': {'url': poster}, 'url': release['html_url'], 'title': f'justrust {tag}'}
    if MP4 in digests:
        card.update(title='Watch the scaled race (10 s, MP4)', url=movie)
    return {'embeds': [card]}
