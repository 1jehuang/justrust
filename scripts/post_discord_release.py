#!/usr/bin/env python3
"""Post one GitHub release announcement to a Discord webhook.

The release workflow publishes releases with GitHub's built-in GITHUB_TOKEN.
GitHub deliberately suppresses most follow-up events created by that token, so
the notifier also listens for successful tag-driven Release workflow runs.
"""

from __future__ import annotations

import argparse
from contextlib import closing
import http.client
import json
import os
import re
import secrets
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

if __package__:
    from . import release_assets as assets
else:
    import release_assets as assets


DISCORD_LIMIT = 2_000
MAX_EMBEDS = 10
MAX_ATTACHMENTS = 10
SOURCE_REPOSITORY = assets.REPOSITORY
STABLE_TAG = assets.STABLE_TAG
GALLERY_LIMIT = 2 * 1024 * 1024
SNOWFLAKE = r"[1-9][0-9]{16,19}"
MARKER_PREFIX = "justrust-discord-announced"
MESSAGE_MARKER_PREFIX = "justrust-discord-message"
MAX_HIGHLIGHTS = 5
PLATFORM_BLOCK = re.compile(
    r"\n?<!-- jcode-platform-availability:start -->.*?"
    r"<!-- jcode-platform-availability:end -->\n?",
    flags=re.DOTALL,
)


def announcement_marker(tag: str) -> str:
    return f"<!-- {MARKER_PREFIX}:{tag} -->"


def already_announced(body: str, tag: str) -> bool:
    return announcement_marker(tag) in body


def valid_snowflake(value: object) -> bool:
    return isinstance(value, str) and re.fullmatch(SNOWFLAKE, value) is not None and int(value) < 2**64


def announcement_receipt(body: str, tag: str) -> str:
    """Never accept a caller's message ID for a media-only refresh."""
    receipt = re.search(rf"^<!-- {MESSAGE_MARKER_PREFIX}:{re.escape(tag)}:({SNOWFLAKE}) -->\r?$", body, re.M)
    if (not receipt or not valid_snowflake(receipt[1]) or announcement_marker(tag) not in body.splitlines()
            or body.count("<!-- justrust-discord-") != 2):
        raise RuntimeError("Expected exactly one announcement and matching Discord message receipt")
    return receipt[1]


def is_stable_client(repository: str, tag: str, release: dict[str, Any]) -> bool:
    return (
        repository == SOURCE_REPOSITORY and STABLE_TAG.fullmatch(tag) is not None
        and release.get("tag_name") == tag
        and release.get("html_url") == f"https://github.com/{repository}/releases/tag/{tag}"
        and release.get("draft") is False and release.get("prerelease") is False
        and isinstance(release.get("published_at"), str) and bool(release["published_at"].strip())
    )


def gallery_embeds(index: Any, tag: str) -> list[dict[str, Any]]:
    """Use reviewed copy verbatim. Never infer a measurement from the release notes."""
    if (not isinstance(index, dict) or type(index.get("schema")) is not int
            or index["schema"] != 1 or not isinstance(index.get("releases"), dict)):
        raise ValueError("Unexpected release visual index")
    versions = index["releases"].get("justrust", {})
    if not isinstance(versions, dict) or tag not in versions:
        return []
    cards = versions[tag]
    if not isinstance(cards, list) or not 1 <= len(cards) <= MAX_EMBEDS:
        raise ValueError("Expected one to ten comparison cards")
    embeds = []
    seen = set()
    for card in cards:
        if (not isinstance(card, dict) or set(card) != {"slug", "title", "description", "sha256"}
                or not all(isinstance(value, str) and value.strip() for value in card.values())):
            raise ValueError("Invalid comparison metadata")
        slug = card["slug"]
        if (len(slug) > 100 or not re.fullmatch(r"perf-[a-z0-9]+(?:-[a-z0-9]+)*", slug)
                or slug in seen or not re.fullmatch(r"[0-9a-f]{64}", card["sha256"])):
            raise ValueError("Invalid or duplicate comparison card")
        seen.add(slug)
        # Bound all ten embeds to 5400 UTF-16 units, below Discord's 6000 limit.
        for key, limit in (("title", 160), ("description", 380)):
            text = card[key]
            if len(text.encode("utf-16-le")) > limit * 2 or re.search(r"[\x00-\x1f@<>]|://|\]\(", text):
                raise ValueError("Expected short plain-text comparison copy")
        embeds.append({
            "title": card["title"], "description": card["description"],
            "url": f"https://jcode.sh/justrust/updates#visual-justrust-{tag}-{slug}",
            "image": {"url": f"https://jcode.sh/release-visuals/discord/justrust/{tag}/"
                             f"{slug}.png?v={card['sha256'][:16]}"},
        })
    return embeds


def release_embeds(repository: str, tag: str, release: dict[str, Any]) -> list[dict[str, Any]]:
    if not is_stable_client(repository, tag, release):
        return []
    try:
        # No credentials, redirects, or URL supplied by a release or index entry.
        with closing(http.client.HTTPSConnection("jcode.sh", timeout=5)) as connection:
            connection.request("GET", "/release-visuals/discord.json", headers={
                "Accept": "application/json", "User-Agent": "justrust-release-bot/1.0",
            })
            response = connection.getresponse()
            if response.status != 200:
                raise ValueError("Unavailable release visual index")
            data = response.read(GALLERY_LIMIT + 1)
            if len(data) > GALLERY_LIMIT:
                raise ValueError("Oversized release visual index")
        return gallery_embeds(json.loads(data), tag)
    except (OSError, http.client.HTTPException, ValueError, RecursionError):
        print("Release visuals unavailable or invalid. Skipping gallery.", file=sys.stderr)
        return []


def release_notes_for_discord(body: str) -> str:
    body = PLATFORM_BLOCK.sub("\n", body)
    body = assets.BLOCK.sub("\n", body)
    body = re.sub(r"<!--.*?-->", "", body, flags=re.DOTALL)
    body = re.sub(
        r"(?im)^\s*(?:\*\*)?Full Changelog(?:\*\*)?:[^\n]*$", "", body
    )
    # Prefer curated highlights over installation instructions and a full commit dump.
    heading = re.search(r"(?im)^(#{1,6})\s+Highlights\s*:?\s*$", body)
    if heading:
        end = re.search(rf"(?m)^#{{1,{len(heading[1])}}}\s+", body[heading.end():])
        body = body[heading.start():heading.end() + end.start()] if end else body[heading.start():]
    return re.sub(r"\n{3,}", "\n\n", body).strip()


def compare_base(*, repository: str, tag: str, release: dict[str, Any], token: str) -> str:
    link = re.search(
        rf"https://github\.com/{re.escape(repository)}/compare/([^\s<>\)]+)",
        release.get("body") or "",
    )
    if link:
        base, separator, head = urllib.parse.unquote(link[1]).rpartition("...")
        if separator and base and head == tag:
            return base
        raise RuntimeError("Release changelog does not compare against the requested tag")
    # Older hand-authored releases may lack a comparison link. Never compare to
    # today's latest tag when refreshing an older announcement.
    releases = github_request(
        f"https://api.github.com/repos/{repository}/releases?per_page=100", token=token
    )
    published = release.get("published_at")
    previous = [
        item for item in releases
        if not item.get("draft") and item.get("tag_name") != tag
        and published and item.get("published_at") and item["published_at"] < published
    ]
    if not previous:
        raise RuntimeError("No previous release found; add a Highlights section to this release")
    return max(previous, key=lambda item: item["published_at"])["tag_name"]


def highlight_subject(message: str) -> str | None:
    subject = message.splitlines()[0].strip() if message else ""
    conventional = re.match(r"^([a-z]+)(?:\([^)]*\))?!?:\s*(.+)$", subject)
    if conventional:
        if conventional[1] in {"docs", "test", "tests", "bench", "chore", "ci", "release", "build"}:
            return None
        subject = conventional[2]
    if not subject or re.search(
        r"(?i)\b(?:fixture|acceptance|benchmark|doctest|evidence)\b|^Merge\b", subject
    ):
        return None
    subject = subject[0].upper() + subject[1:]
    return subject if len(subject) <= 240 else subject[:239].rstrip() + "…"


def is_client_change(files: list[dict[str, Any]]) -> bool:
    def shipped(path: str) -> bool:
        return (
            path.startswith("src/") and path.endswith(".rs")
            or path in {"install.sh", "install.ps1", "ci/install-published-client.py", ".github/workflows/release.yml"}
            or path.startswith("scripts/install")
        )
    return any(
        shipped(item.get("filename", "")) or shipped(item.get("previous_filename", ""))
        for item in files
    )


def build_release_highlights(
    *, repository: str, tag: str, release: dict[str, Any], token: str
) -> str:
    base = compare_base(repository=repository, tag=tag, release=release, token=token)
    comparison = urllib.parse.quote(f"{base}...{tag}", safe="")
    endpoint = f"https://api.github.com/repos/{repository}/compare/{comparison}"
    first = github_request(f"{endpoint}?per_page=100&page=1", token=token)
    count = first.get("total_commits", 0)
    if first.get("status") not in {"ahead", "identical"} or not 0 <= count <= 500:
        raise RuntimeError("Unsupported release comparison; add an explicit Highlights section")
    commits = list(first.get("commits", []))
    for page in range(2, (count + 99) // 100 + 1):
        commits.extend(github_request(f"{endpoint}?per_page=100&page={page}", token=token)["commits"])
    if len(commits) != count:
        raise RuntimeError("Incomplete release comparison; refusing to invent release highlights")
    highlights: list[str] = []
    for commit in reversed(commits):
        subject = highlight_subject(commit.get("commit", {}).get("message", ""))
        if not subject or subject in highlights:
            continue
        sha = urllib.parse.quote(commit["sha"], safe="")
        detail = github_request(
            f"https://api.github.com/repos/{repository}/commits/{sha}", token=token
        )
        # This repository also contains unpublished compiler experiments. Those
        # are not shipping client features merely because their commits share a tag.
        if not is_client_change(detail.get("files", [])):
            continue
        highlights.append(subject)
        if len(highlights) == MAX_HIGHLIGHTS:
            break
    if not highlights:
        raise RuntimeError("No client highlights found; add a Highlights section before announcing")
    return "## Highlights\n\n" + "\n".join(f"- {item}" for item in highlights)


def release_body(*, repository: str, tag: str, release: dict[str, Any], token: str) -> str:
    """Choose the same highlights for the poster and the message, before any truncation."""
    body = release.get("body") or ""
    notes = release_notes_for_discord(body)
    substantive = [
        line for line in notes.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
        and not re.fullmatch(r"\s*<?https?://\S+>?\s*", line)
    ]
    if not substantive:
        return build_release_highlights(repository=repository, tag=tag, release=release, token=token)
    return body


def release_message(*, repository: str, tag: str, release: dict[str, Any], token: str) -> str:
    body = release_body(repository=repository, tag=tag, release=release, token=token)
    return format_message(
        tag=tag, name=release.get("name") or tag, body=body, url=release["html_url"]
    )


def format_message(*, tag: str, name: str, body: str, url: str) -> str:
    title = f"## justrust {tag}" + (f" | {name}" if name and name != tag else "")
    notes = release_notes_for_discord(body)
    message = title if not notes else f"{title}\n{notes}"
    suffix = f"\n… (full notes: <{url}>)"
    if len(message) > DISCORD_LIMIT:
        message = message[: DISCORD_LIMIT - len(suffix)] + suffix
    else:
        link = f"\n<{url}>"
        message = message[: DISCORD_LIMIT - len(link)] + link
    return message


def github_request(
    url: str,
    *,
    token: str,
    method: str = "GET",
    payload: dict[str, Any] | None = None,
) -> Any:
    data = None if payload is None else json.dumps(payload).encode("utf-8")
    request = urllib.request.Request(
        url,
        data=data,
        method=method,
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "User-Agent": "justrust-release-bot/1.0",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)


def fetch_release(*, repository: str, tag: str, token: str) -> dict[str, Any]:
    quoted_tag = urllib.parse.quote(tag, safe="")
    return github_request(
        f"https://api.github.com/repos/{repository}/releases/tags/{quoted_tag}",
        token=token,
    )


def discord_webhook_url(webhook_url: str) -> str:
    parts = urllib.parse.urlsplit(webhook_url)
    # Both multipart and text posts need a message ID to record delivery.
    query = [(key, value) for key, value in urllib.parse.parse_qsl(parts.query, keep_blank_values=True)
             if key.lower() != "wait"]
    query.append(("wait", "true"))
    return urllib.parse.urlunsplit(
        (
            parts.scheme,
            parts.netloc,
            parts.path,
            urllib.parse.urlencode(query),
            parts.fragment,
        )
    )


def announcement_media(repository: str, tag: str, release: dict[str, Any]) -> dict[str, Any]:
    try:
        media = assets.discord_media(repository, tag, release, os.environ.get("JUSTRUST_RELEASE_VISUAL_DIR"))
    except (OSError, RuntimeError, ValueError):
        print("Release visual verification failed. Skipping release files.", file=sys.stderr)
        media = {}
    # Reserve the first card for the poster. A reviewed gallery can fill the
    # remaining slots in order, but must never displace a playable upload.
    if cards := release_embeds(repository, tag, release):
        media["embeds"] = [*media.get("embeds", []), *cards][:MAX_EMBEDS]
    return media


def check_embed_limits(embeds: list[dict[str, Any]]) -> None:
    """Discord counts text across all rich embeds, including preserved ones on edits."""
    if not isinstance(embeds, list) or len(embeds) > MAX_EMBEDS:
        raise ValueError("Expected at most ten Discord embeds")
    text = []
    for embed in embeds:
        text.extend((embed.get("title", ""), embed.get("description", ""),
                     embed.get("author", {}).get("name", ""), embed.get("footer", {}).get("text", "")))
        for field in embed.get("fields", []):
            text.extend((field["name"], field["value"]))
    if sum(len(value.encode("utf-16-le")) for value in text) > 6_000 * 2:
        raise ValueError("Discord embed text exceeds 6000 characters")


def multipart(
    payload: dict[str, Any], attachments: list[assets.Attachment], *, retained: list[str] | tuple[str, ...] = (),
) -> tuple[bytes, str]:
    """Use existing snowflakes only as IDs. New IDs always index the files[] parts."""
    if (not isinstance(attachments, list) or not 1 <= len(attachments) <= len(assets.MIME)
            or any(not isinstance(item, assets.Attachment) for item in attachments)):
        raise ValueError("Expected one or two release attachments")
    if (not isinstance(retained, (list, tuple)) or len(retained) + len(attachments) > MAX_ATTACHMENTS
            or not all(map(valid_snowflake, retained)) or len(set(retained)) != len(retained)):
        raise ValueError("Invalid retained Discord attachment IDs")
    check_embed_limits(payload.get("embeds", []))
    metadata: list[dict[str, Any]] = [{"id": item} for item in retained]
    metadata.extend(item.metadata(i) for i, item in enumerate(attachments))
    if len({item.name for item in attachments}) != len(attachments):
        raise ValueError("Duplicate release attachment")
    boundary = "----justrust-" + secrets.token_hex(16)
    parts = [
        f'--{boundary}\r\nContent-Disposition: form-data; name="payload_json"\r\n'
        'Content-Type: application/json\r\n\r\n'.encode(),
        json.dumps({**payload, "attachments": metadata}).encode(),
    ]
    for i, item in enumerate(attachments):
        mime = assets.MIME[item.name]
        parts.extend((
            f'\r\n--{boundary}\r\nContent-Disposition: form-data; name="files[{i}]"; '
            f'filename="{item.name}"\r\nContent-Type: {mime}\r\n\r\n'.encode(), item.data,
        ))
    parts.append(f'\r\n--{boundary}--\r\n'.encode())
    return b"".join(parts), f"multipart/form-data; boundary={boundary}"


def post_to_discord(
    *, webhook_url: str, content: str, embeds: list[dict[str, Any]] | None = None,
    attachments: list[assets.Attachment] | None = None,
) -> dict[str, Any]:
    # Never allow release copy or commit subjects to ping channel members.
    payload: dict[str, Any] = {"content": content, "allowed_mentions": {"parse": []}}
    if embeds:
        payload["embeds"] = embeds
    if attachments:
        data, mime = multipart(payload, attachments)
    else:
        data, mime = json.dumps(payload).encode("utf-8"), "application/json"
    request = urllib.request.Request(
        discord_webhook_url(webhook_url), data=data,
        headers={"Content-Type": mime, "User-Agent": "justrust-release-bot/1.0"},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            result = json.load(response)
    except urllib.error.HTTPError as error:
        # Only an explicit rejection permits a fresh request. A timeout or
        # server error might follow a successful post. Never replay those.
        if not (attachments or embeds) or error.code not in (400, 403, 413):
            raise
        error.close()
        print("Discord rejected the release media. Sending text only.", file=sys.stderr)
        return post_to_discord(webhook_url=webhook_url, content=content)
    if not isinstance(result, dict) or not result.get("id"):
        raise RuntimeError("Discord accepted the webhook but returned no message id")
    return result


def merged_gallery(previous: Any, embeds: list[dict[str, Any]]) -> list[dict[str, Any]] | None:
    """Never clear an existing card on a partial index or drop unrelated media."""
    if not isinstance(previous, list) or not embeds:
        raise RuntimeError("Missing Discord embed list or reviewed cards")
    root = embeds[0]["image"]["url"].rsplit("/", 1)[0] + "/"
    pending = {card["url"]: card for card in embeds}
    merged = []
    changed = False
    for item in previous:
        # An automatic link preview cannot safely be submitted as a rich embed.
        if (not isinstance(item, dict) or item.get("type", "rich") != "rich"
                or not isinstance(item.get("url", ""), str) or not isinstance(item.get("image", {}), dict)):
            raise RuntimeError("Refusing to replace unrecognized Discord media")
        image = item.get("image", {}).get("url", "")
        card = pending.pop(item.get("url"), None)
        if not card and isinstance(image, str) and not image.startswith(root):
            merged.append(item)
            continue
        if (not card or not isinstance(image, str)
                or not re.fullmatch(re.escape(card["image"]["url"][:-16]) + "[0-9a-f]{16}", image)
                or set(item) - {"title", "description", "url", "image", "type", "flags"}):
            raise RuntimeError("Refusing to drop an existing or manually modified comparison")
        # Ignore proxy URLs, image dimensions and other decoration added by Discord.
        if image != card["image"]["url"] or any(item.get(k) != card[k] for k in ("title", "description")):
            changed = True
        merged.append(card)
    merged.extend(pending.values())
    if len(merged) > MAX_EMBEDS:
        raise RuntimeError("Not enough room for all reviewed comparisons")
    return merged if changed or pending else None


def edit_discord_message(
    *, webhook_url: str, message_id: str, tag: str, release_url: str,
    content: str | None = None, embeds: list[dict[str, Any]] | None = None,
) -> dict[str, Any] | None:
    if (content is None) == (embeds is None):
        raise RuntimeError("Edit either announcement text or gallery, never both")
    if not re.fullmatch(r"[0-9]{1,22}", message_id):
        raise RuntimeError("Discord message id must be a numeric snowflake")
    parts = urllib.parse.urlsplit(webhook_url)
    query = [(k, v) for k, v in urllib.parse.parse_qsl(parts.query, keep_blank_values=True) if k != "wait"]
    webhook_id = None
    if embeds is not None:
        hook = re.fullmatch(rf"https://discord(?:app)?\.com/api(?:/v[0-9]+)?/webhooks/({SNOWFLAKE})/"
                            r"[A-Za-z0-9_-]+/?(?:\?[^#\s]*)?", webhook_url)
        if not hook or (query and (len(query) != 1 or query[0][0] != "thread_id"
                                   or not re.fullmatch(SNOWFLAKE, query[0][1]))):
            raise RuntimeError("Invalid Discord gallery webhook or thread")
        webhook_id = hook[1]
    url = urllib.parse.urlunsplit((
        parts.scheme, parts.netloc, parts.path.rstrip("/") + f"/messages/{message_id}",
        urllib.parse.urlencode(query), "",
    ))
    headers = {"Content-Type": "application/json", "User-Agent": "justrust-release-bot/1.0"}
    with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=30) as response:
        existing = json.load(response)
    if not isinstance(existing, dict) or not isinstance(existing.get("content"), str):
        raise RuntimeError("Missing Discord message content")
    previous = existing["content"]
    title = previous.partition("\n")[0]
    expected = f"## justrust {tag}"
    if (
        existing.get("id") != message_id
        or not (title == expected or title.startswith(expected + " | "))
        or not previous.endswith((f"\n<{release_url}>", f"\n… (full notes: <{release_url}>)"))
    ):
        raise RuntimeError("Refusing to edit a Discord message belonging to another release")
    payload: dict[str, Any] = {"allowed_mentions": {"parse": []}}
    if embeds is not None:
        if existing.get("webhook_id") != webhook_id or (query and existing.get("channel_id") != query[0][1]):
            raise RuntimeError("Refusing to edit a different webhook or thread")
        merged = merged_gallery(existing.get("embeds"), embeds)
        if merged is None:
            return None
        # Omit content, attachments and flags. A gallery refresh only owns embeds.
        payload["embeds"] = merged
    else:
        payload["content"] = content
    request = urllib.request.Request(
        url, method="PATCH", headers=headers,
        data=json.dumps(payload).encode("utf-8"),
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        result = json.load(response)
    if not isinstance(result, dict) or result.get("id") != message_id:
        raise RuntimeError("Discord did not confirm the requested message edit")
    if embeds is not None and (
        result.get("webhook_id") != webhook_id or result.get("channel_id") != existing.get("channel_id")
        or result.get("content") != previous or merged_gallery(result.get("embeds"), embeds) is not None
    ):
        raise RuntimeError("Discord did not confirm the gallery update")
    return result


def refresh_gallery(*, repository: str, tag: str, token: str, webhook_url: str) -> bool:
    """One previously delivered public client release. Never POST or write to GitHub."""
    if repository != SOURCE_REPOSITORY or not STABLE_TAG.fullmatch(tag):
        raise RuntimeError("Expected the canonical repository and a stable client tag")
    release = fetch_release(repository=repository, tag=tag, token=token)
    if not is_stable_client(repository, tag, release):
        raise RuntimeError("Not the requested public stable client release")
    message_id = announcement_receipt(release.get("body") or "", tag)
    embeds = release_embeds(repository, tag, release)
    if not embeds:
        return False
    return edit_discord_message(
        webhook_url=webhook_url, message_id=message_id, tag=tag, release_url=release["html_url"], embeds=embeds,
    ) is not None


def mark_release_announced(
    *, repository: str, release: dict[str, Any], tag: str, token: str,
    message_id: str | None = None,
) -> None:
    body = release.get("body") or ""
    marker = announcement_marker(tag)
    if message_id and not re.fullmatch(r"[0-9]{1,22}", message_id):
        # Still deduplicate the public post, but never insert arbitrary response text.
        message_id = None
    message_marker = f"<!-- {MESSAGE_MARKER_PREFIX}:{tag}:{message_id} -->" if message_id else ""
    if marker in body and (not message_marker or message_marker in body):
        return
    updated_body = body.rstrip()
    if marker not in body:
        updated_body += f"\n\n{marker}"
    if message_marker and message_marker not in body:
        updated_body += f"\n{message_marker}"
    updated_body += "\n"
    github_request(
        f"https://api.github.com/repos/{repository}/releases/{release['id']}",
        token=token,
        method="PATCH",
        payload={"body": updated_body},
    )


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", default=os.environ.get("GITHUB_REF_NAME"))
    parser.add_argument("--repository", default=os.environ.get("GITHUB_REPOSITORY"))
    parser.add_argument("--edit-message-id", default=os.environ.get("DISCORD_RELEASE_MESSAGE_ID"))
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--preview", action="store_true", help="Print the announcement without posting or marking it")
    mode.add_argument("--refresh-gallery", action="store_true", help="Refresh only reviewed cards on the recorded message")
    args = parser.parse_args()
    if args.refresh_gallery and args.edit_message_id:
        parser.error("--refresh-gallery cannot use an explicit message ID")
    return args


def required(value: str | None, description: str) -> str:
    if value:
        return value
    raise SystemExit(f"Missing {description}")


def announce_release(
    *, repository: str, tag: str, token: str, webhook_url: str, message_id: str | None = None
) -> str | None:
    release = fetch_release(repository=repository, tag=tag, token=token)
    if release.get("draft"):
        raise RuntimeError(f"Refusing to announce draft release {tag}")

    body = release.get("body") or ""
    if already_announced(body, tag) and not message_id:
        print(f"Discord announcement for {tag} is already recorded; skipping")
        return None

    content = release_message(repository=repository, tag=tag, release=release, token=token)
    editing = bool(message_id)
    if message_id:
        edit_discord_message(
            webhook_url=webhook_url, message_id=message_id, content=content,
            tag=tag, release_url=release["html_url"],
        )
    else:
        message = post_to_discord(
            webhook_url=webhook_url, content=content, **announcement_media(repository, tag, release),
        )
        message_id = str(message["id"])
    receipt = f" as message {message_id}" if re.fullmatch(r"[0-9]{1,22}", message_id) else ""
    print(f"{'Updated' if editing else 'Posted'} {tag} on Discord{receipt}")

    # Re-fetch immediately before patching so an edit made while the Discord
    # request was in flight is not overwritten with the initially fetched body.
    try:
        latest_release = fetch_release(repository=repository, tag=tag, token=token)
        if latest_release.get("id") != release.get("id"):
            raise RuntimeError("Release changed during announcement")
        mark_release_announced(
            repository=repository, release=latest_release, tag=tag, token=token, message_id=message_id
        )
    except Exception as error:  # noqa: BLE001 - best-effort after public side effect
        # A marker write failure must not turn a successful public post into a
        # failed workflow that an operator is likely to rerun and duplicate.
        print(
            f"::warning::Discord post succeeded, but the release marker failed ({type(error).__name__}).",
            file=sys.stderr,
        )
    return message_id


def main() -> int:
    args = parse_args()
    tag = required(args.tag, "release tag (--tag or GITHUB_REF_NAME)")
    repository = required(
        args.repository, "GitHub repository (--repository or GITHUB_REPOSITORY)"
    )
    token = required(
        os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN"), "GH_TOKEN"
    )
    try:
        if args.preview:
            release = fetch_release(repository=repository, tag=tag, token=token)
            print(release_message(repository=repository, tag=tag, release=release, token=token))
            if not args.edit_message_id and (media := announcement_media(repository, tag, release)):
                if "attachments" in media:
                    media["attachments"] = [item.metadata(i) for i, item in enumerate(media["attachments"])]
                print(json.dumps(media, ensure_ascii=False, indent=2))
            return 0
        webhook_url = required(os.environ.get("DISCORD_RELEASE_WEBHOOK"), "DISCORD_RELEASE_WEBHOOK")
        if args.refresh_gallery:
            try:
                changed = refresh_gallery(repository=repository, tag=tag, token=token, webhook_url=webhook_url)
            except (OSError, http.client.HTTPException, ValueError) as error:
                # A transport failure may include the webhook secret in its URL.
                print(f"Gallery refresh failed ({type(error).__name__}).", file=sys.stderr)
                return 1
            print(f"Discord gallery for {tag}: {'updated' if changed else 'unchanged'}")
            return 0
        announce_release(
            repository=repository,
            tag=tag,
            token=token,
            webhook_url=webhook_url,
            message_id=args.edit_message_id or None,
        )
        return 0
    except urllib.error.HTTPError as error:
        # Neither error bodies nor transport diagnostics are safe to print:
        # both can echo the webhook URL, including its token.
        error.close()
        print(f"HTTP {error.code} while announcing {tag}.", file=sys.stderr)
        return 1
    except (RuntimeError, OSError, http.client.HTTPException, ValueError) as error:
        print(f"Could not confirm {tag} announcement ({type(error).__name__}). Check before retrying.", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
