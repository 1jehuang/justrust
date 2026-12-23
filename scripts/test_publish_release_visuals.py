#!/usr/bin/env python3
"""Offline publication checks. No renderer, credentials, gh or network required."""

from copy import deepcopy
import hashlib
import io
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

if __package__:
    from . import publish_release_visuals as publisher
else:
    import publish_release_visuals as publisher


API = "https://api.github.com/repos/1jehuang/justrust"
WEB = "https://github.com/1jehuang/justrust/releases"
TAG = "v1.2.3"
BASE = "a" * 40
PNG, MP4 = "justrust-update.png", "justrust-update.mp4"
NOTES = "## Highlights\r\n\r\n- Useful news!  \r\n"
ANNOUNCED = f"<!-- justrust-discord-announced:{TAG} -->"
BLOCK = "<!-- justrust-visual:start -->\n![Update](image)\n<!-- justrust-visual:end -->\n"


def asset(name, data):
    return {
        "name": name, "state": "uploaded", "size": len(data), "digest": "sha256:" + hashlib.sha256(data).hexdigest(),
        "browser_download_url": f"{WEB}/download/{TAG}/{name}",
    }


class PublishTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(mock.patch.dict(os.environ, {"GH_TOKEN": "offline"}, clear=True))
        self.enterContext(mock.patch("sys.stdout", new_callable=io.StringIO))
        self.head = "b" * 40
        self.comparison = {"status": "ahead", "merge_base_commit": {"sha": BASE}}
        self.release = {
            "id": 37, "url": f"{API}/releases/37", "html_url": f"{WEB}/tag/{TAG}", "tag_name": TAG,
            "published_at": "2026-01-01T00:00:00Z", "draft": False, "prerelease": False,
            "immutable": False, "body": NOTES, "assets": [{"name": "client.tar.gz"}],
        }
        self.patches = []
        self.api = self.enterContext(mock.patch.object(publisher.github, "github_request", side_effect=self.request))
        self.gh = self.enterContext(mock.patch.object(subprocess, "run", side_effect=self.upload))
        self.visuals = self.enterContext(mock.patch.object(publisher, "renderer")).return_value
        self.visuals.load_recipe.return_value = None
        self.visuals.render_release.side_effect = self.render
        self.files = {PNG: b"picture", MP4: b"movie", "release.md": BLOCK.encode()}

    def request(self, url, *, token, method="GET", payload=None):
        self.assertEqual(token, "offline")
        if method == "PATCH":
            self.assertEqual(url, f"{API}/releases/37")
            self.assertEqual(set(payload), {"body"})
            self.patches.append(payload["body"])
            self.release.update(payload)
            return deepcopy(self.release)
        self.assertEqual(method, "GET")
        if url == f"{API}/releases/tags/{TAG}":
            return deepcopy(self.release)
        if url == f"{API}/commits/refs%2Ftags%2F{TAG}":
            return {"sha": self.head}
        self.assertEqual(url, f"{API}/compare/{BASE}...{self.head}?per_page=1")
        return self.comparison

    def render(self, tag, output, release, token):
        self.assertEqual((tag, release, token), (TAG, self.release, "offline"))
        output.mkdir()
        for name, data in self.files.items():
            (output / name).write_bytes(data)

    def upload(self, command, *, cwd, check, timeout):
        self.assertEqual(command[:4], ["gh", "release", "upload", TAG])
        self.assertEqual(command[-2:], ["--repo", "github.com/1jehuang/justrust"])
        self.assertTrue(check)
        self.assertLessEqual(timeout, 120)
        for name in command[4:-2]:
            self.assertIn(name, (PNG, MP4))
            self.assertNotIn(name, [a["name"] for a in self.release["assets"]])
            self.release["assets"].append(asset(name, (cwd / name).read_bytes()))

    def publish(self):
        publisher.run(TAG, self.root / str(self.visuals.render_release.call_count), publish=True)

    def test_preview_is_read_only_even_for_historical_immutable_release(self):
        self.release.update(immutable=True, body=NOTES + ANNOUNCED)
        output = self.root / "preview"
        with mock.patch("sys.argv", ["publisher", "--tag", TAG, "--output", str(output)]):
            self.assertEqual(publisher.main(), 0)
        self.assertEqual((output / PNG).read_bytes(), b"picture")
        self.gh.assert_not_called()
        self.assertFalse(self.patches)

    def test_verified_upload_and_body_only_append_once(self):
        self.visuals.load_recipe.return_value = {"evidence": BASE}
        args = ["publisher", "--publish", "--tag", TAG, "--output", str(self.root / "new")]
        with mock.patch("sys.argv", args):
            self.assertEqual(publisher.main(), 0)
            self.assertEqual(publisher.main(), 0)
        self.api.assert_any_call(f"{API}/compare/{BASE}...{self.head}?per_page=1", token="offline")
        self.visuals.render_release.assert_called_once()
        self.gh.assert_called_once()
        self.assertEqual(self.gh.call_args.args[0][4:-2], [PNG, MP4])
        self.assertEqual(self.patches, [NOTES + "\n\n" + BLOCK])

    def test_png_only_and_resume_with_verified_existing_asset(self):
        del self.files[MP4]
        self.release["body"] = None
        self.release["assets"].append(asset(PNG, self.files[PNG]))
        self.publish()
        self.gh.assert_not_called()
        self.assertEqual(self.patches, [BLOCK])

    def test_lost_patch_confirmation_does_not_duplicate_on_replay(self):
        def uncertain(*args, **kwargs):
            result = self.request(*args, **kwargs)
            return {} if kwargs.get("method") == "PATCH" else result

        self.api.side_effect = uncertain
        with self.assertRaisesRegex(RuntimeError, "did not confirm"):
            self.publish()
        self.publish()
        self.gh.assert_called_once()
        self.assertEqual(len(self.patches), 1)

    def test_foreign_repository_invalid_tags_and_missing_token_fail_before_github(self):
        for tag in ("v1", "v01.2.3", "v1.2.3-rc1", "v1.2.3/other", "v1.2.3\n", "v１.2.3"):
            with self.subTest(tag=tag), self.assertRaises(RuntimeError):
                publisher.run(tag, self.root / "out", publish=True)
        for env in ({"GITHUB_REPOSITORY": "other/justrust"}, {"GH_TOKEN": ""}):
            with mock.patch.dict(os.environ, env), self.assertRaises(RuntimeError):
                self.publish()
        self.api.assert_not_called()
        self.gh.assert_not_called()

    def test_release_identity_and_mutability_must_be_verified(self):
        for change in (
            {"url": "https://example.org/37"}, {"html_url": f"{WEB}/tag/v9.9.9"}, {"id": True},
            {"tag_name": "v9.9.9"}, {"published_at": ""}, {"draft": True}, {"prerelease": True},
            {"immutable": True}, {"immutable": None}, {"assets": None}, {"body": []},
        ):
            with self.subTest(change=change), mock.patch.dict(self.release, change), self.assertRaises(RuntimeError):
                self.publish()
        self.visuals.render_release.assert_not_called()
        self.gh.assert_not_called()
        self.assertFalse(self.patches)

    def test_existing_or_incomplete_markers_are_never_repaired(self):
        for marker in (ANNOUNCED, f"<!-- justrust-discord-message:{TAG}:123 -->", BLOCK, "<!-- justrust-visual:end -->"):
            self.release["body"] = NOTES + marker
            self.publish()
        self.visuals.render_release.assert_not_called()
        self.gh.assert_not_called()
        self.assertFalse(self.patches)

    def test_evidence_must_be_full_and_in_tag_history(self):
        for base in (None, BASE.upper(), "abcd123", "../other", "0" * 40):
            self.visuals.load_recipe.return_value = {"evidence": base}
            with self.assertRaisesRegex(RuntimeError, "full evidence"):
                self.publish()
        self.visuals.load_recipe.return_value = {"evidence": BASE}
        for status, merge_base in (("behind", BASE), ("diverged", BASE), ("ahead", "c" * 40)):
            self.comparison = {"status": status, "merge_base_commit": {"sha": merge_base}}
            with self.assertRaisesRegex(RuntimeError, "not in the published tag"):
                self.publish()
        self.visuals.render_release.assert_not_called()
        self.gh.assert_not_called()
        self.assertFalse(self.patches)

    def test_cannot_render_without_verified_tag_commit(self):
        for invalid in (None, "bad", "0" * 40):
            self.head = invalid
            with self.assertRaisesRegex(RuntimeError, "tag commit"):
                self.publish()
        self.visuals.render_release.assert_not_called()
        self.gh.assert_not_called()

    def test_fresh_output_and_complete_files_required_before_upload(self):
        with self.assertRaisesRegex(RuntimeError, "new output"):
            publisher.run(TAG, self.root, publish=True)
        for change in ({PNG: b""}, {MP4: b""}, {"release.md": b"notes"}, {"release.md": (BLOCK * 2).encode()}):
            with mock.patch.dict(self.files, change), self.assertRaises(RuntimeError):
                self.publish()
        self.gh.assert_not_called()
        self.assertFalse(self.patches)

    def test_no_upload_over_conflicting_or_ambiguous_assets(self):
        png = asset(PNG, self.files[PNG])
        for assets in ([png, png], [{**png, "digest": None}], [asset(PNG, b"other")],
                       [{**png, "state": "starter"}], [{**png, "browser_download_url": "https://example.org"}]):
            self.release["assets"] = assets
            with self.assertRaisesRegex(RuntimeError, "unverified release asset"):
                self.publish()
        self.gh.assert_not_called()
        self.assertFalse(self.patches)

    def test_partial_upload_failure_can_resume_without_replacing_png(self):
        def interrupted(*args, **kwargs):
            self.release["assets"].append(asset(PNG, self.files[PNG]))
            raise subprocess.CalledProcessError(1, "gh")

        self.gh.side_effect = interrupted
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish()
        self.assertFalse(self.patches)
        self.gh.side_effect = self.upload
        self.publish()
        self.assertEqual(self.gh.call_args.args[0][4:-2], [MP4])
        self.assertEqual(len(self.patches), 1)

    def test_missing_or_corrupt_upload_never_linked(self):
        self.gh.side_effect = None  # gh reports success without adding the assets
        with self.assertRaisesRegex(RuntimeError, "missing"):
            self.publish()
        self.gh.side_effect = lambda *a, **kw: self.release["assets"].append(asset(PNG, b"other"))
        with self.assertRaisesRegex(RuntimeError, "unverified release asset"):
            self.publish()
        self.assertFalse(self.patches)

    def test_concurrent_edit_during_render_aborts_before_upload(self):
        def edit(*args):
            self.render(*args)
            self.release["body"] += "Manual edit."

        self.visuals.render_release.side_effect = edit
        with self.assertRaisesRegex(RuntimeError, "notes changed"):
            self.publish()
        self.gh.assert_not_called()
        self.assertFalse(self.patches)

    def test_refetch_after_upload_checks_for_races_before_append(self):
        for change in ({"id": 38, "url": f"{API}/releases/38"}, {"body": ANNOUNCED}, {"immutable": True}):
            def race(*args, **kwargs):
                self.upload(*args, **kwargs)
                self.release.update(change)

            with self.subTest(change=change), mock.patch.dict(self.release, assets=[]), self.assertRaises(RuntimeError):
                self.gh.side_effect = race
                self.publish()
        self.gh.side_effect = lambda *a, **kw: setattr(self, "head", "c" * 40)
        with self.assertRaisesRegex(RuntimeError, "tag moved"):
            self.publish()
        self.assertFalse(self.patches)


if __name__ == "__main__":
    unittest.main()
