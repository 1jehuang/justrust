#!/usr/bin/env python3
"""Preview a receipted JustRust announcement. Only --apply edits its Discord media."""
from __future__ import annotations

import argparse
from contextlib import closing
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlsplit

if __package__:
    from . import discord_media_edit as edit, post_discord_release as discord
    from . import publish_release_visuals as publisher, release_assets as assets, release_visuals as visuals
else:
    import discord_media_edit as edit
    import post_discord_release as discord
    import publish_release_visuals as publisher
    import release_assets as assets
    import release_visuals as visuals


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def public_asset(tag: str, name: str, digest: str) -> bytes:
    """One bounded anonymous download. Never forward tokens or follow release prose."""
    path = f"/{assets.REPOSITORY}/releases/download/{tag}/{name}"
    with closing(http.client.HTTPSConnection('github.com', timeout=30)) as github:
        github.request('GET', path)
        response = github.getresponse()
        target = urlsplit(response.getheader('Location', ''))
        if (response.status != 302 or target.scheme != 'https' or target.fragment
                or target.netloc != 'release-assets.githubusercontent.com' or not target.path.startswith('/')):
            raise RuntimeError('Expected the public GitHub release asset host')
    with closing(http.client.HTTPSConnection(target.netloc, timeout=30)) as cdn:
        cdn.request('GET', target.path + '?' + target.query)
        response = cdn.getresponse()
        data = response.read(assets.MAX_BYTES + 1) if response.status == 200 else b''
    if not 0 < len(data) <= assets.MAX_BYTES or 'sha256:' + sha256(data) != digest:
        raise RuntimeError('Published release artifact did not match its SHA-256')
    return data


def media_for(tag: str, release: dict, recipe: dict, output: Path, *, prepare: bool) -> dict:
    """Only prepare renders or downloads. Apply checks this run's files again, in memory."""
    digests = assets.uploaded(release)
    body = release['body'].replace('\r\n', '\n')
    expected = visuals.markdown(tag, recipe, []).strip()
    if recipe['graphic'] == 'walkthrough':
        if digests or assets.VISUAL in body:
            raise RuntimeError('Cannot backfill over existing release artwork')
        if prepare:
            visuals.render(tag, output, recipe, [])
        block, files = assets.rendered_files(output)
        if block != expected:
            raise RuntimeError('Rendered walkthrough differs from its recipe')
        return assets.native_media(f"justrust {tag}. {recipe['alt']}", 'Illustrated update (10 s)', files)

    # v0.1.133 shipped before the race duration changed. Keep the original files,
    # not today's rerender. Do not recreate a missing clip on Discord.
    if tag == 'v0.1.133':
        expected = expected.replace('Watch the scaled race (10 s, MP4)', 'Watch the scaled race (5 s, MP4)')
    if (recipe['graphic'] != 'race' or digests.keys() != assets.MIME.keys()
            or body.count(assets.VISUAL) != 2 or expected not in body):
        raise RuntimeError('Expected the original, published race and poster')
    if prepare:
        files = {name: public_asset(tag, name, digest) for name, digest in digests.items()}
        output.mkdir(parents=True)
        for name, data in files.items():
            (output / name).write_bytes(data)
        (output / 'release.md').write_text(expected + '\n', encoding='utf-8')
    media = assets.discord_media(assets.REPOSITORY, tag, release, str(output))
    if not media.get('attachments'):
        raise RuntimeError('Missing verified native assets')
    return media


def run(tag: str, output: Path, *, apply: str | None = None, verify: bool = False) -> str:
    prepare = apply is None and not verify
    repo = os.environ.get('GITHUB_REPOSITORY', assets.REPOSITORY)
    token = os.environ.get('GH_TOKEN')
    if (repo != assets.REPOSITORY or not token or not tag.startswith('v0.1.')
            or not assets.STABLE_TAG.fullmatch(tag) or os.environ.get('DISCORD_RELEASE_MESSAGE_ID')):
        raise RuntimeError('Expected a public JustRust client tag, GH_TOKEN and no explicit message ID')
    if any(p.is_symlink() for p in (output, *output.parents)) or (prepare and output.exists()):
        raise RuntimeError('Use a new review directory without symlinks')
    if not prepare:
        required = {'GITHUB_ACTIONS': 'true', 'GITHUB_REPOSITORY': assets.REPOSITORY,
                    'GITHUB_REF': 'refs/heads/stable', 'GITHUB_EVENT_NAME': 'workflow_dispatch',
                    'GITHUB_RUN_ATTEMPT': '1', 'MODE': 'verify' if verify else 'apply'}
        if ((apply is not None and (verify or not re.fullmatch('[0-9a-f]{64}', apply)))
                or not os.environ.get('DISCORD_RELEASE_WEBHOOK')
                or any(os.environ.get(k) != v for k, v in required.items())):
            raise RuntimeError('Expected a fresh stable dispatch and an approved digest for edits')

    recipe = visuals.load_recipe(tag)
    if not recipe:
        raise RuntimeError('Historical edits require a reviewed recipe')
    release = publisher.verified_release(tag, token, publish=False)
    message_id = discord.announcement_receipt(release['body'] or '', tag)
    head = publisher.tag_commit(tag, token)
    publisher.verify_evidence(recipe, head, token)
    content = discord.release_message(repository=repo, tag=tag, release=release, token=token)
    media = media_for(tag, release, recipe, output, prepare=prepare)
    retain_clip = recipe['graphic'] == 'race'
    review = {
        'repository': repo, 'revision': os.environ.get('GITHUB_SHA'), 'tag': tag, 'commit': head,
        'evidence': recipe['evidence'], 'release_id': release['id'],
        'body_sha256': sha256(release['body'].encode()), 'channel_id': edit.CHANNEL_ID,
        'message_id': message_id, 'content': content, 'embeds': media['embeds'],
        'source': 'published' if retain_clip else 'walkthrough',
        'attachments': [
            {'filename': item.name, 'description': item.description, 'size': len(item.data),
             'sha256': sha256(item.data), 'action': 'retain' if retain_clip and item.name == assets.MP4 else 'upload'}
            for item in media['attachments']
        ],
    }
    data = (json.dumps(review, ensure_ascii=False, sort_keys=True, indent=2) + '\n').encode()
    digest = sha256(data)
    manifest = output / 'review.json'
    if prepare:
        with manifest.open('xb') as f:
            f.write(data)
        print(f'Preview only: {tag} message {message_id}, review.json SHA-256 {digest}')
        return digest
    # Approval binds the target, receipt, exact text, evidence, media bytes and
    # edit operation. Never read instructions or a destination from an artifact.
    if ((not verify and apply != digest) or manifest.is_symlink() or not manifest.is_file()
            or manifest.stat().st_size != len(data) or manifest.read_bytes() != data):
        raise RuntimeError('Release, message or media changed since preview. Review a new preview')
    result = edit.update_media(webhook_url=os.environ['DISCORD_RELEASE_WEBHOOK'], tag=tag,
                               message_id=message_id, content=content, retain_clip=retain_clip,
                               verify_only=verify, **media)
    print(f'{tag} message {message_id}: {result}. Verified clip metadata and poster bytes on Discord, text unchanged.')
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('--tag', required=True)
    parser.add_argument('--output', type=Path, required=True, help='New preview directory, or same-run files for apply')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--apply', metavar='REVIEW_SHA256', help='Edit the recorded Discord message in place')
    mode.add_argument('--verify', action='store_true', help='Check the recorded message using GET only')
    args = parser.parse_args()
    try:
        run(args.tag, args.output, apply=args.apply, verify=args.verify)
    except RuntimeError as exc:
        print(f'Media refresh stopped: {exc}', file=sys.stderr)
        return 1
    except (OSError, ValueError, ImportError, http.client.HTTPException, subprocess.SubprocessError) as exc:
        # Never log signed URLs, webhook paths or external response bodies.
        print(f'Media refresh stopped: {type(exc).__name__}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
