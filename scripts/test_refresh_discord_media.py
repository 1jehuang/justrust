"""Offline review-to-edit integration tests. No live credentials or network."""
import hashlib
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

if __package__:
    from . import refresh_discord_media as refresh
else:
    import refresh_discord_media as refresh


assets, discord, edit = refresh.assets, refresh.discord, refresh.edit
TAG = 'v0.1.131'
RACE = 'v0.1.133'
MESSAGE = '1234567890123456789'
HOOK = '1234567890123456790'
URL = f'https://discord.com/api/webhooks/{HOOK}/mock-webhook'
FILES = {assets.PNG: b'poster', assets.MP4: b'clip'}


def release(tag):
    body = (f'## Highlights\n- Check a build.\n\n{discord.announcement_marker(tag)}\n'
            f'<!-- justrust-discord-message:{tag}:{MESSAGE} -->\n')
    uploads = []
    if tag == RACE:
        block = refresh.visuals.markdown(tag, refresh.visuals.load_recipe(tag), [])
        body += block.replace('(10 s, MP4)', '(5 s, MP4)')
        for name, data in FILES.items():
            uploads.append({'name': name, 'state': 'uploaded', 'size': len(data),
                            'digest': 'sha256:' + hashlib.sha256(data).hexdigest(),
                            'browser_download_url': f'{assets.WEB}/download/{tag}/{name}'})
    return {'tag_name': tag, 'published_at': '2026-12-25', 'draft': False, 'prerelease': False,
            'id': 42, 'url': f'{assets.API}/releases/42', 'html_url': f'{assets.WEB}/tag/{tag}',
            'body': body, 'assets': uploads}


def render(tag, output, recipe, items):
    output.mkdir()
    (output / 'release.md').write_text(refresh.visuals.markdown(tag, recipe, items))
    for name, data in FILES.items():
        (output / name).write_bytes(data)


class RefreshTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.out = self.root / 'review'
        self.manifest = self.out / 'review.json'
        self.enterContext(mock.patch.dict(os.environ, {
            'GH_TOKEN': 'mock-token', 'GITHUB_SHA': 'b' * 40, 'GITHUB_ACTIONS': 'true',
            'GITHUB_REPOSITORY': assets.REPOSITORY, 'GITHUB_RUN_ATTEMPT': '1',
            'GITHUB_REF': 'refs/heads/stable', 'GITHUB_EVENT_NAME': 'workflow_dispatch', 'MODE': 'apply',
        }, clear=True))
        self.enterContext(mock.patch('sys.stdout', io.StringIO()))
        self.fetch = self.enterContext(mock.patch.object(discord, 'fetch_release', return_value=release(TAG)))
        self.github = self.enterContext(mock.patch.object(discord, 'github_request', side_effect=AssertionError))
        self.head = self.enterContext(mock.patch.object(refresh.publisher, 'tag_commit', return_value='a' * 40))
        self.evidence = self.enterContext(mock.patch.object(refresh.publisher, 'verify_evidence'))
        self.render = self.enterContext(mock.patch.object(refresh.visuals, 'render', side_effect=render))
        self.download = self.enterContext(mock.patch.object(refresh, 'public_asset',
                                                            side_effect=lambda tag, name, digest: FILES[name]))
        self.request = self.enterContext(mock.patch.object(edit, '_request', side_effect=AssertionError))
        self.cdn = self.enterContext(mock.patch.object(edit, '_verify_poster'))
        self.enterContext(mock.patch.object(discord, 'post_to_discord', side_effect=AssertionError))

    def preview(self, tag=TAG):
        self.fetch.return_value = release(tag)
        digest = refresh.run(tag, self.out)
        self.assertEqual(digest, hashlib.sha256(self.manifest.read_bytes()).hexdigest())
        self.evidence.assert_called_with(refresh.visuals.load_recipe(tag), self.head.return_value, 'mock-token')
        self.request.assert_not_called()
        self.github.assert_not_called()
        self.assertNotIn('mock-token', self.manifest.read_text())
        os.environ['DISCORD_RELEASE_WEBHOOK'] = URL
        return digest

    def test_prepare_real_edit_payload_then_verified_replay(self):
        for tag in (TAG, 'v0.1.132', RACE):
            with self.subTest(tag=tag):
                self.out = self.root / tag
                self.manifest = self.out / 'review.json'
                os.environ.pop('DISCORD_RELEASE_WEBHOOK', None)
                self.request.reset_mock(side_effect=True)
                self.render.reset_mock()
                digest = self.preview(tag)
                review = json.loads(self.manifest.read_text())
                race = tag == RACE
                self.assertEqual(self.render.call_count, 0 if race else 1)
                self.assertEqual([a['action'] for a in review['attachments']],
                                 ['retain' if race else 'upload', 'upload'])
                self.assertEqual(review['embeds'][0]['title'], 'Measured results' if race else 'What changed')
                if race:
                    self.assertIn('5 s', review['attachments'][0]['description'])
                video, image = [{'id': str(int(HOOK) + n), 'filename': name, 'size': len(FILES[name]),
                                 'content_type': assets.MIME[name]} for n, name in enumerate((assets.MP4, assets.PNG), 1)]
                bare = {'id': MESSAGE, 'webhook_id': HOOK, 'channel_id': edit.CHANNEL_ID,
                        'content': review['content'], 'embeds': [], 'attachments': [video] if race else []}
                complete = dict(bare, attachments=[video, image], embeds=review['embeds'])
                self.request.side_effect = [bare, {'id': MESSAGE}, complete, complete, complete]
                self.assertEqual(refresh.run(tag, self.out, apply=digest), 'updated')
                self.assertEqual(refresh.run(tag, self.out, apply=digest), 'unchanged')
                with mock.patch.dict(os.environ, MODE='verify'):
                    self.assertEqual(refresh.run(tag, self.out, verify=True), 'verified')
                    with self.assertRaises(RuntimeError):
                        refresh.run(tag, self.out, apply=digest)
                self.assertEqual([len(c.args) for c in self.request.call_args_list], [2, 3, 2, 2, 2])
                self.cdn.assert_called_with(complete, FILES[assets.PNG])
                patch = self.request.call_args_list[1]
                self.assertTrue(patch.args[1].endswith('/messages/' + MESSAGE))
                form, mime = patch.args[2]
                self.assertIn('multipart/form-data', mime)
                self.assertNotIn(b'"content":', form)
                self.assertIn(b'"allowed_mentions": {"parse": []}', form)
                self.assertEqual(b'filename="justrust-update.mp4"' in form, not race)
                self.assertEqual(video['id'].encode() in form, race)
                self.assertIn(b'filename="justrust-update.png"', form)
                self.assertEqual(self.render.call_count, 0 if race else 1)
                self.github.assert_not_called()
        self.assertEqual(self.download.call_count, 2)

    def test_approval_is_bound_to_receipt_notes_commit_code_and_media(self):
        digest = self.preview()
        original = self.fetch.return_value
        for changes in [dict(id=43, url=f'{assets.API}/releases/43'),
                        dict(body=original['body'].replace(MESSAGE, HOOK)),
                        dict(body=original['body'].replace('Check', 'Fix')),
                        dict(body=original['body'] + '<!-- note -->'), dict(draft=True)]:
            self.fetch.return_value = dict(original, **changes)
            with self.subTest(changes=changes), self.assertRaises(RuntimeError):
                refresh.run(TAG, self.out, apply=digest)
        self.fetch.return_value = original
        with mock.patch.dict(os.environ, GITHUB_SHA='c' * 40), self.assertRaises(RuntimeError):
            refresh.run(TAG, self.out, apply=digest)
        self.head.return_value = 'c' * 40
        with self.assertRaises(RuntimeError):
            refresh.run(TAG, self.out, apply=digest)
        self.head.return_value = 'a' * 40
        for name in (assets.PNG, assets.MP4, 'review.json', 'release.md'):
            path = self.out / name
            data = path.read_bytes()
            path.write_bytes(b'Z' + data[1:])
            with self.subTest(name=name), self.assertRaises(RuntimeError):
                refresh.run(TAG, self.out, apply=digest)
            path.write_bytes(data)
        self.request.assert_not_called()

    def test_no_automatic_backfill_or_manual_target(self):
        for tag in ('v0.1.130', 'v0.1.133-beta', 'v0.1.0131', 'v0.1.131/..', 'v1.2.3'):
            with self.subTest(tag=tag), self.assertRaises(RuntimeError):
                refresh.run(tag, self.out)
        for change in ({'DISCORD_RELEASE_MESSAGE_ID': MESSAGE}, {'GITHUB_REPOSITORY': 'fork/justrust'},
                       {'GH_TOKEN': ''}):
            with mock.patch.dict(os.environ, change), self.assertRaises(RuntimeError):
                refresh.run(TAG, self.out)
        self.fetch.assert_not_called()
        self.request.assert_not_called()

    def test_preview_is_fresh_and_apply_is_manual_stable_only(self):
        digest = self.preview()
        with self.assertRaises(RuntimeError):
            refresh.run(TAG, self.out)
        for change in ({'GITHUB_REF': 'refs/heads/main'}, {'GITHUB_EVENT_NAME': 'release'},
                       {'GITHUB_ACTIONS': ''}, {'GITHUB_RUN_ATTEMPT': '2'}, {'DISCORD_RELEASE_WEBHOOK': ''}):
            with mock.patch.dict(os.environ, change), self.assertRaises(RuntimeError):
                refresh.run(TAG, self.out, apply=digest)
        for bad in ('', 'a' * 63, 'a' * 64, digest.upper(), digest + '\n'):
            with self.assertRaises(RuntimeError):
                refresh.run(TAG, self.out, apply=bad)
        link = self.root / 'link'
        link.symlink_to(self.out, target_is_directory=True)
        with self.assertRaises(RuntimeError):
            refresh.run(TAG, link, apply=digest)
        self.request.assert_not_called()

    def test_reject_missing_or_conflicting_published_files_or_receipts(self):
        race = release(RACE)
        for tag, change in ((TAG, {'body': ''}), (TAG, {'body': release(TAG)['body'] * 2}),
                            (TAG, {'body': release(TAG)['body'].replace(MESSAGE, str(2**64))}),
                            (TAG, {'body': release(TAG)['body'] + assets.VISUAL}),
                            (RACE, {'assets': race['assets'][:1]}), (RACE, {'assets': []}),
                            (RACE, {'body': race['body'].replace('5 s, MP4', '10 s, MP4')})):
            self.fetch.return_value = dict(release(tag), **change)
            with self.subTest(tag=tag, key=list(change)), self.assertRaises(RuntimeError):
                refresh.run(tag, self.out)
        self.render.assert_not_called()
        self.download.assert_not_called()
        self.request.assert_not_called()
        self.fetch.return_value = race
        self.download.side_effect = lambda *args: b'not published'
        with self.assertRaisesRegex(RuntimeError, 'unverified'):
            refresh.run(RACE, self.out)

    def test_evidence_failure_precedes_render_and_download(self):
        self.evidence.side_effect = RuntimeError('not in tag')
        with self.assertRaisesRegex(RuntimeError, 'not in tag'):
            refresh.run(TAG, self.out)
        self.render.assert_not_called()
        self.download.assert_not_called()
        self.request.assert_not_called()


class PublicAssetTests(unittest.TestCase):
    def test_only_anonymous_github_download_with_matching_digest(self):
        host = 'release-assets.githubusercontent.com'
        target = f'https://{host}/asset?signature=example'
        digest = 'sha256:' + hashlib.sha256(b'poster').hexdigest()
        for redirect, data, ok in [(target, b'poster', True), (target, b'other', False),
                                   (target.replace(host, 'other.test'), b'poster', False),
                                   (target.replace('https:', 'http:'), b'poster', False)]:
            with self.subTest(redirect=redirect), mock.patch.object(refresh.http.client, 'HTTPSConnection') as conn:
                github, cdn = mock.Mock(), mock.Mock()
                conn.side_effect = [github, cdn]
                github.getresponse.return_value.status = 302
                github.getresponse.return_value.getheader.return_value = redirect
                cdn.getresponse.return_value.status = 200
                cdn.getresponse.return_value.read.return_value = data
                if not ok:
                    with self.assertRaises(RuntimeError):
                        refresh.public_asset(RACE, assets.PNG, digest)
                    if redirect != target:
                        cdn.request.assert_not_called()
                    continue
                self.assertEqual(refresh.public_asset(RACE, assets.PNG, digest), b'poster')
                github.request.assert_called_once_with('GET', f'/{assets.REPOSITORY}/releases/download/{RACE}/{assets.PNG}')
                cdn.request.assert_called_once_with('GET', '/asset?signature=example')
                cdn.getresponse.return_value.read.assert_called_once_with(assets.MAX_BYTES + 1)

    def test_only_apply_and_readback_have_a_webhook(self):
        path = Path(__file__).resolve().parents[1] / '.github/workflows/discord-media-refresh.yml'
        source = path.read_text()
        before, apply = source.split('      - name: Edit the recorded message and verify readback')
        apply, verify = apply.split('      - name: Verify the recorded message without edits')
        self.assertNotIn('secrets.', before)
        for text in ('contents: read', 'workflow_dispatch:', "github.ref == 'refs/heads/stable'",
                     "github.run_attempt == '1'", 'persist-credentials: false', 'sha256sum --check --strict',
                     'group: justrust-discord-', 'ref: ${{ github.sha }}'):
            self.assertIn(text, before)
        self.assertIn("inputs.mode == 'apply'", apply)
        self.assertIn('secrets.DISCORD_RELEASE_WEBHOOK', apply)
        self.assertIn('--apply "$APPROVAL"', apply)
        self.assertIn("inputs.mode == 'verify'", verify)
        self.assertIn('--verify', verify)
        self.assertNotIn('--apply', verify)
        for text in ('contents: write', 'post_discord_release.py', 'download-artifact', 'message_id:', 'workflow_run:'):
            self.assertNotIn(text, source)


if __name__ == '__main__':
    unittest.main()
