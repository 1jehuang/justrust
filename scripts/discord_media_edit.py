"""Add reviewed native media to one receipted justrust announcement, never repost it."""
from __future__ import annotations

from contextlib import closing
import http.client
import json
import re
from urllib.parse import urlsplit

if __package__:
    from . import post_discord_release as discord, release_assets as assets
else:
    import post_discord_release as discord
    import release_assets as assets


CHANNEL_ID = "1527606470613667872"  # Jcode #release-notes, not a thread
MAX_RESPONSE = 1024 * 1024
SUPPRESS_EMBEDS = 1 << 2  # We cannot make a poster visible by changing message flags.
WEBHOOK = re.compile(
    rf"https://(discord(?:app)?\.com)(/api(?:/v[0-9]+)?/webhooks/({discord.SNOWFLAKE})/"
    r"[A-Za-z0-9_-]+)/?(?:\?wait=(?:true|false))?"
)
POSTER = re.compile(
    rf"https://(?:cdn\.discordapp\.com|media\.discordapp\.net)/attachments/{CHANNEL_ID}/"
    rf"({discord.SNOWFLAKE})/{re.escape(assets.PNG)}(?:\?[^#\s]*)?"
)


def _request(host: str, path: str, form: tuple[bytes, str] | None = None) -> dict:
    # A fresh direct connection cannot follow a redirect or retry an uncertain write.
    method = "GET" if form is None else "PATCH"
    headers = {"Accept": "application/json", "User-Agent": "justrust-release-bot/1.0"}
    body = None
    if form is not None:
        body, headers["Content-Type"] = form
    status = message = None
    try:
        with closing(http.client.HTTPSConnection(host, timeout=30)) as connection:
            connection.request(method, path, body=body, headers=headers)
            response = connection.getresponse()
            status = response.status
            if status == 200:
                data = response.read(MAX_RESPONSE + 1)
                if len(data) <= MAX_RESPONSE:
                    message = json.loads(data)
    except Exception:
        # Transport errors can contain the webhook path. Don't even chain them.
        message = None
    if not isinstance(message, dict):
        detail = f" (HTTP {status})" if type(status) is int and status != 200 else ""
        raise RuntimeError(f"Discord media {method} failed{detail}")
    return message


def _desired(attachments: list, embeds: list) -> dict[str, assets.Attachment]:
    if not isinstance(attachments, list) or not 1 <= len(attachments) <= 2:
        raise RuntimeError("Expected a reviewed poster and optional clip")
    files = {}
    for item in attachments:
        if (not isinstance(item, assets.Attachment) or not isinstance(item.name, str)
                or item.name not in (assets.PNG, assets.MP4) or item.name in files
                or not isinstance(item.data, bytes) or not 0 < len(item.data) <= assets.MAX_BYTES
                or not isinstance(item.description, str) or not item.description.strip()):
            raise RuntimeError("Invalid release media attachment")
        files[item.name] = item
    if (assets.PNG not in files or not isinstance(embeds, list) or len(embeds) != 1
            or not isinstance(embeds[0], dict) or set(embeds[0]) - {"title", "description", "image"}
            or not isinstance(embeds[0].get("title"), str) or not embeds[0]["title"].strip()
            or not isinstance(embeds[0].get("description", ""), str)
            or embeds[0].get("image") != {"url": f"attachment://{assets.PNG}"}):
        raise RuntimeError("Expected one release poster embed")
    return files


def _matches_poster(actual: object, expected: dict, ids: dict[str, str]) -> bool:
    if (not isinstance(actual, dict) or actual.get("type", "rich") != "rich"
            or type(actual.get("content_scan_version", 0)) is not int
            or set(actual) - {"type", "flags", "content_scan_version"} != set(expected)
            or any(actual.get(k) != expected.get(k) for k in ("title", "description"))
            or not isinstance(actual.get("image"), dict)):
        return False
    image = actual["image"]
    url = image.get("url")
    mime = assets.MIME[assets.PNG]
    if not isinstance(url, str) or image.get("content_type", mime) != mime:
        return False
    if url == expected["image"]["url"]:
        return assets.PNG in ids
    # Discord can fold the PNG into the embed, leaving just a signed CDN URL.
    match = POSTER.fullmatch(url)
    return (match is not None and discord.valid_snowflake(match[1]) and match[1] != ids.get(assets.MP4)
            and (assets.PNG not in ids or match[1] == ids[assets.PNG]))


def _state(message: dict, files: dict[str, assets.Attachment], embed: dict) -> tuple[bool, str | None]:
    """Return (complete, native clip ID). Never repair ambiguous or partial posters."""
    attachments, embeds = message.get("attachments"), message.get("embeds")
    flags = message.get("flags", 0)
    extra_media = ("components", "stickers", "sticker_items", "poll", "message_snapshots")
    if (not isinstance(attachments, list) or not isinstance(embeds, list)
            or type(flags) is not int or flags & SUPPRESS_EMBEDS
            or any(message.get(k) for k in extra_media)):
        raise RuntimeError("Missing or unrecognized Discord media")
    ids = {}
    for item in attachments:
        name = item.get("filename") if isinstance(item, dict) else None
        if (not isinstance(name, str) or name not in files or name in ids
                or not discord.valid_snowflake(item.get("id")) or item["id"] in ids.values()
                or item.get("content_type") != assets.MIME[name] or type(item.get("size")) is not int
                or item["size"] != len(files[name].data)):
            raise RuntimeError("Refusing to replace an unverified Discord attachment")
        ids[name] = item["id"]
    video_id = ids.get(assets.MP4)
    if not embeds and assets.PNG not in ids:
        return False, video_id
    if (len(embeds) != 1 or (assets.MP4 in files and not video_id)
            or not _matches_poster(embeds[0], embed, ids)):
        raise RuntimeError("Refusing unrelated or incomplete Discord media")
    return True, video_id


def _verify_poster(message: dict, expected: bytes) -> None:
    """Check the embedded file itself, not just its title. Never send webhook credentials."""
    url = message["embeds"][0]["image"]["url"]
    if url == f"attachment://{assets.PNG}":
        url = next((a.get("url") for a in message["attachments"] if a["filename"] == assets.PNG), None)
    if not isinstance(url, str) or not POSTER.fullmatch(url):
        raise RuntimeError("Missing canonical Discord poster URL")
    target = urlsplit(url)
    status = None
    try:
        with closing(http.client.HTTPSConnection(target.netloc, timeout=20)) as cdn:
            cdn.request("GET", target.path + ("?" + target.query if target.query else ""))
            response = cdn.getresponse()
            status = response.status
            if status == 200 and response.read(len(expected) + 1) == expected:
                return
    except Exception:
        # Signed URLs, including query strings, are never diagnostic copy.
        pass
    detail = f" (HTTP {status})" if type(status) is int else ""
    raise RuntimeError(f"Discord poster did not match the reviewed PNG{detail}")


def _describe(message: dict) -> None:
    """Only schema names and match results, never media URLs or message text."""
    def keys(obj):
        return ','.join(sorted(k for k in obj if re.fullmatch('[a-z_]{1,32}', k)))

    cards = message.get("embeds")
    if isinstance(cards, list) and len(cards) == 1 and isinstance(cards[0], dict):
        card = cards[0]
        image = card.get("image")
        if isinstance(image, dict):
            url = image.get("url")
            canonical = isinstance(url, str) and POSTER.fullmatch(url) is not None
            print(f"Discord embed keys: {keys(card)}. Image keys: {keys(image)}. Canonical CDN: {canonical}.")


def update_media(*, webhook_url: str, message_id: str, tag: str, content: str,
                 attachments: list, embeds: list, retain_clip: bool = False, verify_only: bool = False) -> str:
    """The caller verifies the release, message receipt, text, and reviewed native media."""
    hook = WEBHOOK.fullmatch(webhook_url) if isinstance(webhook_url, str) else None
    if not hook or not discord.valid_snowflake(hook[3]) or not discord.valid_snowflake(message_id):
        raise RuntimeError("Invalid Discord webhook or message ID")
    link = f"<{assets.WEB}/tag/{tag}>"
    if (not isinstance(tag, str) or not tag.startswith("v0.1.") or not assets.STABLE_TAG.fullmatch(tag)
            or not isinstance(content, str) or not content.startswith(f"## justrust {tag}\n")
            or not content.endswith((f"\n{link}", f"\n… (full notes: {link})"))):
        raise RuntimeError("Expected the exact justrust release title and terminal link")
    files = _desired(attachments, embeds)
    host, endpoint, webhook_id = hook.groups()
    path = f"{endpoint}/messages/{message_id}"

    def read_state() -> tuple[bool, str | None]:
        message = _request(host, path)
        author = message.get("author", {})
        if (message.get("id") != message_id or message.get("webhook_id") != webhook_id
                or message.get("channel_id") != CHANNEL_ID or message.get("content") != content
                or not isinstance(author, dict) or author.get("id", webhook_id) != webhook_id
                or author.get("bot", True) is not True):
            raise RuntimeError("Discord announcement identity or text does not match")
        if verify_only:
            _describe(message)
        state = _state(message, files, embeds[0])
        if state[0]:
            _verify_poster(message, files[assets.PNG].data)
        return state

    complete, video_id = read_state()
    if verify_only:
        if not complete:
            raise RuntimeError("Discord media not complete. Verification never edits messages")
        return "verified"
    if complete:
        return "unchanged"
    if bool(video_id) is not retain_clip:
        raise RuntimeError("Discord clip presence differs from the approved edit")
    payload = {"allowed_mentions": {"parse": []}, "embeds": embeds}
    uploads = [files[assets.PNG]] if video_id else attachments
    form = discord.multipart(payload, uploads, retained=[video_id] if video_id else [])
    if _request(host, path, form).get("id") != message_id:
        raise RuntimeError("Discord did not confirm the requested edit")
    complete, current_id = read_state()
    if not complete or (video_id and video_id != current_id):
        raise RuntimeError("Discord did not retain the requested release media")
    return "updated"
