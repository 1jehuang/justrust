#!/usr/bin/env python3
"""Render a public justrust release locally. Only --publish writes to GitHub."""

from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

if __package__:
    from . import post_discord_release as github
else:
    import post_discord_release as github


REPOSITORY = "1jehuang/justrust"
API = f"https://api.github.com/repos/{REPOSITORY}"
WEB = f"https://github.com/{REPOSITORY}/releases"
STABLE_TAG = re.compile(r"v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}")
SHA = re.compile(r"(?!0{40})[0-9a-f]{40}")
PNG, MP4 = "justrust-update.png", "justrust-update.mp4"
VISUAL = "<!-- justrust-visual:"


def renderer():
    # Help and replay checks do not need Pillow or FFmpeg.
    if __package__:
        from . import release_visuals
    else:
        import release_visuals
    return release_visuals


def verified_release(tag: str, token: str, publish: bool) -> dict:
    release = github.fetch_release(repository=REPOSITORY, tag=tag, token=token)
    if not (
        isinstance(release, dict) and type(release.get("id")) is int and release["id"] > 0
        and release.get("url") == f"{API}/releases/{release['id']}"
        and release.get("html_url") == f"{WEB}/tag/{tag}" and release.get("tag_name") == tag
        and release.get("draft") is False and release.get("prerelease") is False
        and isinstance(release.get("published_at"), str) and release["published_at"].strip()
        and "body" in release and (release["body"] is None or isinstance(release["body"], str))
    ):
        raise RuntimeError("Expected the requested public stable justrust release")
    if publish and (release.get("immutable") is not False or not isinstance(release.get("assets"), list)):
        raise RuntimeError("Cannot verify a mutable release and its assets")
    return release


def tag_commit(tag: str, token: str) -> str:
    # Resolve the actual tag, not a branch of the same name or target_commitish.
    commit = github.github_request(f"{API}/commits/refs%2Ftags%2F{tag}", token=token)
    sha = commit.get("sha") if isinstance(commit, dict) else None
    if not isinstance(sha, str) or not SHA.fullmatch(sha):
        raise RuntimeError("Missing release tag commit")
    return sha


def verify_evidence(recipe: dict | None, head: str, token: str) -> None:
    if recipe is None:
        return
    base = recipe.get("evidence")
    if not isinstance(base, str) or not SHA.fullmatch(base):
        raise RuntimeError("Expected a full evidence commit SHA")
    result = github.github_request(f"{API}/compare/{base}...{head}?per_page=1", token=token)
    if (not isinstance(result, dict) or result.get("status") not in ("ahead", "identical")
            or not isinstance(result.get("merge_base_commit"), dict) or result["merge_base_commit"].get("sha") != base):
        raise RuntimeError("Evidence commit is not in the published tag")


def rendered_files(output: Path) -> tuple[str, dict[str, str]]:
    markdown = output / "release.md"
    if markdown.is_symlink() or not markdown.is_file():
        raise RuntimeError("Missing rendered release block")
    block = markdown.read_text(encoding="utf-8").strip()
    if (not block.startswith(VISUAL + "start -->") or not block.endswith(VISUAL + "end -->")
            or block.count(VISUAL) != 2 or "<!-- justrust-discord-" in block):
        raise RuntimeError("Expected one complete release visual block")
    digests = {}
    for name in (PNG, MP4):
        path = output / name
        if name == MP4 and not path.exists() and not path.is_symlink():
            continue
        if path.is_symlink() or not path.is_file() or not path.stat().st_size:
            raise RuntimeError(f"Invalid rendered asset: {name}")
        digests[name] = "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()
    return block, digests


def missing_assets(release: dict, digests: dict[str, str]) -> list[str]:
    pending = digests.copy()
    for asset in release["assets"]:
        if not isinstance(asset, dict) or not isinstance(asset.get("name"), str):
            raise RuntimeError("Invalid release asset metadata")
        name = asset.get("name")
        if name not in (PNG, MP4):
            continue
        if (name not in pending or asset.get("state") != "uploaded" or asset.get("digest") != pending[name]
                or asset.get("browser_download_url") != f"{WEB}/download/{release['tag_name']}/{name}"):
            raise RuntimeError(f"Conflicting or unverified release asset: {name}")
        del pending[name]
    return list(pending)


def run(tag: str, output: Path, *, publish: bool = False) -> None:
    if (os.environ.get("GITHUB_REPOSITORY", REPOSITORY) != REPOSITORY
            or len(tag) > 250 or not STABLE_TAG.fullmatch(tag)):
        raise RuntimeError("Expected 1jehuang/justrust and a stable vX.Y.Z tag")
    token = os.environ.get("GH_TOKEN")
    if not token:
        raise RuntimeError("Missing GH_TOKEN")
    release = verified_release(tag, token, publish)
    release_id, original = release["id"], release["body"]
    body = original or ""
    if publish and (github.already_announced(body, tag) or "<!-- justrust-discord-" in body or VISUAL in body):
        print(f"Skipping {tag}: existing announcement or visual marker")
        return
    if output.exists() or output.is_symlink():
        raise RuntimeError("Expected a new output directory")
    head = tag_commit(tag, token)
    visuals = renderer()
    verify_evidence(visuals.load_recipe(tag), head, token)
    visuals.render_release(tag, output, release, token)
    block, digests = rendered_files(output)
    if not publish:
        print(f"Rendered {tag} in {output} (preview only)")
        return

    def refresh() -> dict:
        if tag_commit(tag, token) != head:
            raise RuntimeError("Release tag moved")
        latest = verified_release(tag, token, publish=True)
        if latest["id"] != release_id or latest["body"] != original:
            raise RuntimeError("Release or notes changed during publication")
        return latest

    # Resume a partial upload only if every existing file matches. Never clobber.
    pending = missing_assets(refresh(), digests)
    if pending:
        subprocess.run(
            ["gh", "release", "upload", tag, *pending, "--repo", f"github.com/{REPOSITORY}"],
            cwd=output, check=True, timeout=90,
        )
        if missing_assets(refresh(), digests):
            raise RuntimeError("Uploaded release assets are missing")
    updated = (body + "\n\n" if body else "") + block + "\n"
    result = github.github_request(
        f"{API}/releases/{release_id}", token=token, method="PATCH", payload={"body": updated},
    )
    if not isinstance(result, dict) or result.get("id") != release_id or result.get("body") != updated:
        raise RuntimeError("GitHub did not confirm the release notes update")
    print(f"Published release visuals for {tag}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--output", type=Path, required=True, help="New directory for rendered files")
    parser.add_argument("--publish", action="store_true", help="Upload verified assets and append release notes")
    args = parser.parse_args()
    try:
        run(args.tag, args.output, publish=args.publish)
    except (ImportError, OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(f"Release visuals failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
