"""Exercise the complete edit protocol with synthetic messages and no network."""
import io
import json
import unittest
from unittest import mock

if __package__:
    from . import discord_media_edit as edit, release_assets as assets
else:
    import discord_media_edit as edit
    import release_assets as assets


HOOK, MESSAGE, CHANNEL = "1234567890123456789", "1234567890123456790", "1527606470613667872"
PATH = f"/api/v10/webhooks/{HOOK}/mock-token_1"
URL = f"https://discord.com{PATH}"
TAG = "v0.1.234"
LINK = f"<https://github.com/1jehuang/justrust/releases/tag/{TAG}>"
TEXT = f"## justrust {TAG}\n- Faster checks.\n{LINK}"
PNG = assets.Attachment(assets.PNG, "Poster alt", b"PNG data")
MP4 = assets.Attachment(assets.MP4, "Illustrated update (10 s). Poster alt", b"MP4 data")
EMBED = {"title": "What changed", "image": {"url": f"attachment://{PNG.name}"}}
PAYLOAD = {"allowed_mentions": {"parse": []}, "embeds": [EMBED]}
VIDEO = {"id": "1234567890123456791", "filename": MP4.name, "content_type": "video/mp4", "size": len(MP4.data)}
IMAGE = {"id": "1234567890123456792", "filename": PNG.name, "content_type": "image/png", "size": len(PNG.data)}
CDN = f"https://cdn.discordapp.com/attachments/{CHANNEL}/{IMAGE['id']}/{PNG.name}?ex=abc&is=def&hm=123"
CARD = {**EMBED, "type": "rich", "flags": 0, "image": {"url": CDN, "width": 1280, "height": 720}}
BARE = {"id": MESSAGE, "webhook_id": HOOK, "channel_id": CHANNEL, "author": {"id": HOOK, "bot": True},
        "content": TEXT, "attachments": [], "embeds": []}
CLIP = {**BARE, "attachments": [VIDEO]}
COMPLETE = {**CLIP, "embeds": [CARD]}
ACK = {"id": MESSAGE}
EDIT = ["GET", "PATCH", "GET"]


def response(value):
    if isinstance(value, Exception):
        return value
    status, body = value if isinstance(value, tuple) else (200, value)
    result = io.BytesIO(body if isinstance(body, bytes) else json.dumps(body).encode())
    result.status = status
    return result


class MediaEditTests(unittest.TestCase):
    def update(self, *replies, **changes):
        args = dict(webhook_url=URL, message_id=MESSAGE, tag=TAG, content=TEXT,
                    attachments=[MP4, PNG], embeds=[EMBED])
        with (
            mock.patch.object(edit.http.client, "HTTPSConnection") as self.https,
            mock.patch.object(edit, "_verify_poster") as self.poster,
            mock.patch.object(edit.discord, "multipart", return_value=(b"form", "multipart/form-data")) as self.form,
        ):
            self.client = self.https.return_value
            self.client.getresponse.side_effect = [response(item) for item in replies]
            return edit.update_media(**{**args, **changes})

    def assert_methods(self, expected):
        self.assertEqual([c.args[0] for c in self.client.request.call_args_list], expected)
        self.assertEqual(self.https.call_count, len(expected))
        self.assertEqual(self.client.close.call_count, len(expected))
        self.assertEqual(self.form.call_count, expected.count("PATCH"))

    def refuse(self, *replies, methods=("GET",), **changes):
        with self.assertRaises(RuntimeError) as error:
            self.update(*replies, **changes)
        self.assertNotIn("mock-token", str(error.exception))
        self.assertNotIn("https://", str(error.exception))
        self.assertIsNone(error.exception.__context__)
        self.assert_methods(list(methods))

    def test_bare_message_gets_one_media_only_patch_and_fresh_get(self):
        self.assertEqual(self.update(BARE, ACK, COMPLETE, webhook_url=URL + "?wait=true"), "updated")
        self.assert_methods(EDIT)
        self.form.assert_called_once_with(PAYLOAD, [MP4, PNG], retained=[])
        self.assertEqual(self.https.call_args_list, [mock.call("discord.com", timeout=30)] * 3)
        for call in self.client.request.call_args_list:
            self.assertEqual(call.args[1], f"{PATH}/messages/{MESSAGE}")
            if call.args[0] == "PATCH":
                self.assertEqual(call.kwargs["body"], b"form")
                self.assertEqual(call.kwargs["headers"]["Content-Type"], "multipart/form-data")
            else:
                self.assertIsNone(call.kwargs["body"])

    def test_preserves_existing_clip_by_id_uploading_only_poster(self):
        url = URL.replace("discord.com/api/v10", "discordapp.com/api") + "/?wait=false"
        text = TEXT.replace(LINK, f"… (full notes: {LINK})")
        result = self.update({**CLIP, "content": text}, ACK, {**COMPLETE, "content": text},
                             webhook_url=url, content=text, retain_clip=True)
        self.assertEqual(result, "updated")
        self.assert_methods(EDIT)
        self.form.assert_called_once_with(PAYLOAD, [PNG], retained=[VIDEO["id"]])
        self.assertEqual(self.https.call_args.args[0], "discordapp.com")
        self.assertEqual(self.client.request.call_args.args[1], f"{PATH.replace('/v10', '')}/messages/{MESSAGE}")

    def test_refuse_changed_source_but_allow_verified_noop(self):
        self.refuse(BARE, retain_clip=True)
        self.refuse(CLIP, retain_clip=False)
        for retain_clip in (True, False):
            self.assertEqual(self.update(COMPLETE, retain_clip=retain_clip), "unchanged")
            self.assert_methods(["GET"])

    def test_verification_cannot_turn_a_partial_message_into_a_write(self):
        self.refuse(BARE, verify_only=True)
        self.refuse(CLIP, verify_only=True, retain_clip=True)
        scanned = dict(COMPLETE, embeds=[dict(CARD, content_scan_version=3)])
        with mock.patch("sys.stdout", io.StringIO()) as output:
            self.assertEqual(self.update(scanned, verify_only=True), "verified")
        self.assertNotIn(CDN, output.getvalue())
        self.assertNotIn(TEXT, output.getvalue())
        self.assert_methods(["GET"])
        self.poster.assert_called_once_with(scanned, PNG.data)
        self.refuse(dict(COMPLETE, embeds=[dict(CARD, content_scan_version="no")]))

    def test_verify_png_bytes_only_from_expected_discord_cdn_without_credentials(self):
        for message in (COMPLETE, dict(COMPLETE, embeds=[EMBED], attachments=[VIDEO, dict(IMAGE, url=CDN)])):
            with mock.patch.object(edit.http.client, "HTTPSConnection") as conn:
                client = conn.return_value
                client.getresponse.return_value = response(PNG.data)
                edit._verify_poster(message, PNG.data)
                conn.assert_called_once_with("cdn.discordapp.com", timeout=20)
                client.request.assert_called_once_with("GET", CDN.removeprefix("https://cdn.discordapp.com"))
                client.close.assert_called_once()
        for error in (b'other', PNG.data + b'x', (302, b''), TimeoutError(CDN)):
            with mock.patch.object(edit.http.client, "HTTPSConnection") as conn, self.assertRaises(RuntimeError) as e:
                conn.return_value.getresponse.side_effect = [response(error)]
                edit._verify_poster(COMPLETE, PNG.data)
            self.assertNotIn(CDN, str(e.exception))
            self.assertIsNone(e.exception.__context__)
        with mock.patch.object(edit.http.client, "HTTPSConnection") as conn, self.assertRaises(RuntimeError):
            edit._verify_poster(dict(COMPLETE, embeds=[EMBED], attachments=[dict(IMAGE, url=URL)]), PNG.data)
        conn.assert_not_called()

    def test_poster_only_edit_and_noop(self):
        poster = {**BARE, "embeds": [CARD]}
        self.assertEqual(self.update(BARE, ACK, poster, attachments=[PNG]), "updated")
        self.assert_methods(EDIT)
        self.form.assert_called_once_with(PAYLOAD, [PNG], retained=[])
        self.assertEqual(self.update(poster, attachments=[PNG]), "unchanged")
        self.assert_methods(["GET"])
        self.refuse(CLIP, attachments=[PNG])

    def test_noop_for_complete_native_clip_and_full_poster(self):
        proxy = {**CARD, "image": {"url": CDN.split("?")[0].replace("cdn.discordapp.com", "media.discordapp.net")}}
        for card, files in ((CARD, [VIDEO]), (proxy, [VIDEO]), (CARD, [IMAGE, VIDEO]), (EMBED, [VIDEO, IMAGE])):
            with self.subTest(card=card, files=files):
                self.assertEqual(self.update({**BARE, "embeds": [card], "attachments": files}), "unchanged")
                self.assert_methods(["GET"])

    def test_optional_embed_description_must_match_exactly(self):
        expected = [{**EMBED, "description": "Approved caption"}]
        complete = {**COMPLETE, "embeds": [{**CARD, "description": "Approved caption"}]}
        self.assertEqual(self.update(complete, embeds=expected), "unchanged")
        self.assert_methods(["GET"])
        self.refuse(COMPLETE, embeds=expected)

    def test_rejects_untrusted_targets_before_network(self):
        for url in (URL.replace("https:", "http:"), URL.replace(".com/", ".com.invalid/"),
                    URL.replace(".com/", ".com:443/"), URL.replace(".com/", ".com@other.test/"),
                    URL.replace(HOOK, "123"), URL.replace(HOOK, str(2**64)), URL + "/messages/1",
                    URL + "#fragment", URL + "?thread_id=" + MESSAGE, URL + "?wait=true&wait=false",
                    URL + "?wait=false&thread_id=" + CHANNEL, URL + "\n"):
            with self.subTest(url=url):
                self.refuse(methods=[], webhook_url=url)
        for message_id in (None, int(MESSAGE), "123", "../other", str(2**64), "0" + MESSAGE):
            self.refuse(methods=[], message_id=message_id)
        for text in (TEXT.replace("## justrust", "## other"), TEXT.replace(TAG, TAG + "0", 1),
                     TEXT.replace("1jehuang", "other"), TEXT + "\nextra", TEXT.replace(LINK, LINK[1:-1])):
            self.refuse(methods=[], content=text)
        for tag in ("v0.1.0234", "v0.1.234-beta", "v0.2.234", "v0.1.234/other"):
            self.refuse(methods=[], tag=tag, content=TEXT.replace(TAG, tag))

    def test_rejects_unexpected_desired_media_before_network(self):
        for files in (None, [], [MP4], [PNG, PNG], [PNG, MP4, MP4], [PNG._replace(name="other.png")],
                      [PNG._replace(data=b"")], [PNG._replace(description="")], [PNG, {"filename": MP4.name}]):
            self.refuse(methods=[], attachments=files)
        with mock.patch.object(assets, "MAX_BYTES", 2):
            self.refuse(methods=[])
        for cards in ([], [CARD], [EMBED, EMBED], [{**EMBED, "title": ""}],
                      [{**EMBED, "url": URL}], [{**EMBED, "image": {"url": CDN}}]):
            self.refuse(methods=[], embeds=cards)

    def test_verifies_identity_and_exact_text_before_and_after_patch(self):
        for change in ({"id": HOOK}, {"channel_id": MESSAGE}, {"webhook_id": MESSAGE},
                       {"author": {"id": MESSAGE, "bot": True}}, {"author": {"id": HOOK, "bot": False}},
                       {"content": TEXT.replace("Faster", "Changed")}, {"content": TEXT + "\n"}):
            self.refuse({**BARE, **change})
            self.refuse(BARE, COMPLETE, {**COMPLETE, **change}, methods=EDIT)

    def test_never_replaces_unrecognized_media_or_partial_posters(self):
        for change in ({"attachments": None}, {"embeds": None}, {"attachments": [None]},
                       {"attachments": [IMAGE]}, {"attachments": [VIDEO, VIDEO]},
                       {"flags": 4}, {"components": [{}]}, {"message_snapshots": [{"message": COMPLETE}]},
                       {"embeds": [CARD]}, {"embeds": [EMBED], "attachments": [VIDEO]},
                       {"embeds": [CARD, CARD], "attachments": [VIDEO]}):
            self.refuse({**BARE, **change})
        for change in ({"id": "0"}, {"id": str(2**64)}, {"id": int(VIDEO["id"])}, {"size": True},
                       {"size": VIDEO["size"] + 1}, {"filename": "other.mp4"}, {"content_type": "image/gif"}):
            self.refuse({**CLIP, "attachments": [{**VIDEO, **change}]})
        for change in ({"id": VIDEO["id"]}, {"id": MESSAGE}, {"size": 99}, {"content_type": "image/jpeg"}):
            self.refuse({**COMPLETE, "attachments": [VIDEO, {**IMAGE, **change}]})

    def test_only_matches_the_expected_full_image_and_copy(self):
        for url in (CDN.replace("cdn.", "evil."), CDN.replace(CHANNEL, HOOK), CDN.replace(PNG.name, "other.png"),
                    CDN.replace(IMAGE["id"], VIDEO["id"]), CDN + "#fragment", "attachment://other.png", URL):
            self.refuse({**COMPLETE, "embeds": [{**CARD, "image": {"url": url}}]})
        for change in ({"title": "Different"}, {"image": None}, {"description": "Different"},
                       {"image": {"url": CDN, "content_type": "image/gif"}},
                       {"type": "link"}, {"thumbnail": CARD["image"]}, {"footer": {"text": "Keep"}}):
            self.refuse({**COMPLETE, "embeds": [{**CARD, **change}]})

    def test_fresh_readback_must_confirm_video_id_and_full_image(self):
        for result in (BARE, CLIP, {**COMPLETE, "attachments": []},
                       {**COMPLETE, "attachments": [{**VIDEO, "id": MESSAGE}]},
                       {**COMPLETE, "attachments": [{**VIDEO, "size": 1}]},
                       {**COMPLETE, "embeds": [{"title": EMBED["title"], "thumbnail": CARD["image"]}]},
                       {**COMPLETE, "embeds": [{**CARD, "image": {"url": "https://other.test/image.png"}}]}):
            self.refuse(CLIP, COMPLETE, result, methods=EDIT, retain_clip=True)

    def test_never_follows_redirects_retries_or_leaks_webhook(self):
        for error in ((307, {"location": URL}), (429, {"message": URL}), (500, URL), TimeoutError(URL),
                      b"not JSON", b" " * (edit.MAX_RESPONSE + 1) + b"{}", [], None):
            self.refuse(error)
            self.refuse(BARE, error, methods=EDIT[:2])
            self.refuse(BARE, ACK, error, methods=EDIT)
        self.refuse(BARE, {"id": HOOK}, methods=EDIT[:2])


if __name__ == "__main__":
    unittest.main()
