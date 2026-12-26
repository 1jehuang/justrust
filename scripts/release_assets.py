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
MIME = {PNG: 'image/png', MP4: 'video/mp4'}
MAX_BYTES = 8 * 1024 * 1024
VIDEO_LABELS = {
    'Watch the scaled race (5 s, MP4)': 'Scaled race (5 s)',
    'Watch the scaled race (10 s, MP4)': 'Scaled race (10 s)',
    'Watch the illustrated update (10 s, MP4)': 'Illustrated update (10 s)',
}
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


def _check_upload(name: str, data: bytes) -> None:
    if (type(name) is not str or name not in MIME
            or not isinstance(data, bytes) or not 0 < len(data) <= MAX_BYTES):
        raise ValueError('Invalid release attachment name or size')


class Attachment(NamedTuple):
    name: str
    description: str
    data: bytes

    def metadata(self, index: int = 0) -> dict:
        _check_upload(self.name, self.data)
        if (not isinstance(self.description, str) or not self.description.strip()
                or len(self.description.encode('utf-16-le')) > 1024 * 2):
            raise ValueError('Invalid release attachment description')
        return {'id': index, 'filename': self.name, 'description': self.description}


def native_media(alt: str, video_label: str, files: dict[str, bytes]) -> dict:
    """Keep a verified clip playable and show its poster as a full-width image."""
    if (not isinstance(alt, str) or not alt.strip() or len(alt.encode('utf-16-le')) > 900 * 2
            or re.search(r'[\[\]\x00-\x1f<>@]', alt)):
        raise ValueError('Invalid release poster description')
    if ((video_label != '' and video_label not in VIDEO_LABELS.values())
            or not isinstance(files, dict) or set(files) != ({PNG, MP4} if video_label else {PNG})):
        raise ValueError('Release files do not match the video label')
    for name, data in files.items():
        _check_upload(name, data)
    attachments = []
    if video_label:
        attachments.append(Attachment(MP4, f'{video_label}. {alt}', files[MP4]))
    attachments.append(Attachment(PNG, alt, files[PNG]))
    title = 'Measured results' if video_label.startswith('Scaled race (') else 'What changed'
    return {
        'attachments': attachments,
        'embeds': [{'title': title, 'image': {'url': f'attachment://{PNG}'}}],
    }


def discord_media(repository: str, tag: str, release: dict, directory: str | None) -> dict:
    """Use same-run verified files, or canonical links when no local render is available."""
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
    alts = re.findall(rf'^!\[(justrust {re.escape(tag)}\. [^\[\]\r\n<>@]+)\]\({re.escape(poster)}\)$', block, re.M)
    titles = re.findall(rf'\[([^\[\]\r\n]*)\]\({re.escape(movie)}\)', block)
    if (len(alts) != 1 or len(alts[0]) > 900 or PNG not in digests
            or len(titles) != int(MP4 in digests) or block.count(movie) != len(titles)
            or (titles and titles[0] not in VIDEO_LABELS)):
        return {}
    if directory and Path(directory).exists():
        local, files = rendered_files(Path(directory))
        if (block != local or missing_assets(digests, files)
                or any(item['size'] != len(files[item['name']]) for item in release['assets']
                       if item['name'] in files)):
            raise RuntimeError('Release visuals changed before the announcement')
        return native_media(alts[0], VIDEO_LABELS[titles[0]] if titles else '', files)
    # A read-only preview or a resumed announcement has no local render. Do
    # not fetch binaries with credentials or forward any URL from release prose.
    card = {'image': {'url': poster}, 'url': release['html_url'], 'title': f'justrust {tag}'}
    if titles:
        card.update(title=titles[0], url=movie)
    return {'embeds': [card]}
