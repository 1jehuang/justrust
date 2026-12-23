"""Offline handoff from the release publisher to the actual Discord wire format."""
from copy import deepcopy
from email.parser import BytesParser
from email.policy import default
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest import mock
import urllib.error

if __package__:
    from . import publish_release_visuals as publisher, release_visuals as visuals
else:
    import publish_release_visuals as publisher
    import release_visuals as visuals


discord = publisher.github
assets = publisher.assets
TAG = 'v0.1.133'
WEBHOOK = 'https://discord.test/webhook?thread_id=123'
NOTES = '## Highlights\n\n- Useful client change.\n'


class DeliveryTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.output = root / 'review'
        self.enterContext(mock.patch.dict(os.environ, {
            'GH_TOKEN': 'offline', 'JUSTRUST_RELEASE_VISUAL_DIR': str(self.output),
            'PATH': os.environ.get('PATH', os.defpath),
        }, clear=True))
        self.stdout = self.enterContext(mock.patch('sys.stdout', io.StringIO()))
        self.enterContext(mock.patch('sys.stderr', io.StringIO()))
        self.enterContext(mock.patch('http.client.HTTPSConnection', side_effect=TimeoutError))
        self.send = self.enterContext(mock.patch.object(discord.urllib.request, 'urlopen'))
        self.send.return_value = io.BytesIO(b'{"id":"123"}')
        self.api = self.enterContext(mock.patch.object(discord, 'github_request', side_effect=self.github))
        self.gh = self.enterContext(mock.patch.object(publisher, 'subprocess'))
        self.gh.run.side_effect = self.upload
        self.head = 'b' * 40
        self.release = {
            'id': 50, 'url': f'{assets.API}/releases/50', 'html_url': f'{assets.WEB}/tag/{TAG}',
            'published_at': '2026-01-01T00:00:00Z', 'draft': False, 'prerelease': False,
            'immutable': False, 'tag_name': TAG, 'body': NOTES, 'assets': [],
        }
        self.args = dict(repository=assets.REPOSITORY, tag=TAG, token='offline', webhook_url=WEBHOOK)

    def github(self, url, *, token, method='GET', payload=None):
        self.assertEqual(token, 'offline')
        if method == 'PATCH':
            self.assertEqual(url, self.release['url'])
            self.assertEqual(set(payload), {'body'})
            self.release.update(payload)
        elif '/commits/' in url:
            return {'sha': self.head}
        elif '/compare/' in url:
            return {'status': 'ahead', 'merge_base_commit': {'sha': visuals.load_recipe(TAG)['evidence']}}
        else:
            self.assertEqual(url, f'{assets.API}/releases/tags/{TAG}')
        return deepcopy(self.release)

    def upload(self, command, *, cwd, **kwargs):
        self.assertEqual(command[:4], ['gh', 'release', 'upload', TAG])
        for name in command[4:-2]:
            data = (cwd / name).read_bytes()
            self.release['assets'].append({
                'name': name, 'size': len(data), 'state': 'uploaded',
                'digest': 'sha256:' + hashlib.sha256(data).hexdigest(),
                'browser_download_url': f'{assets.WEB}/download/{TAG}/{name}',
            })

    def stage(self, movie=False):
        self.output.mkdir()
        recipe = visuals.load_recipe(TAG)
        block = visuals.markdown(TAG, recipe if movie else dict(recipe, graphic='bars'), [])
        self.release['body'] += '\n' + block
        (self.output / 'release.md').write_text(block)
        names = [assets.PNG, assets.MP4] if movie else [assets.PNG]
        for name in names:
            (self.output / name).write_bytes(b'\x00\r\n\xff' + name.encode() + b'\n')
        self.upload(['gh', 'release', 'upload', TAG, *names, '--repo', 'fixture'], cwd=self.output)

    def assert_native(self, filename, mime):
        self.assertEqual(discord.announce_release(**self.args), '123')
        request, = self.send.call_args.args
        self.assertEqual(request.full_url, WEBHOOK + '&wait=true')
        headers = ''.join(f'{key}: {value}\r\n' for key, value in request.header_items())
        wire = (headers + '\r\n').encode() + request.data
        meta, file = BytesParser(policy=default).parsebytes(wire).iter_parts()
        self.assertEqual(meta.get_param('name', header='content-disposition'), 'payload_json')
        self.assertEqual(file.get_param('name', header='content-disposition'), 'files[0]')
        self.assertEqual((file.get_filename(), file.get_content_type()), (filename, mime))
        self.assertEqual(file.get_payload(decode=True), (self.output / filename).read_bytes())
        payload = json.loads(meta.get_payload(decode=True))
        self.assertEqual(payload['allowed_mentions'], {'parse': []})
        self.assertIn('Useful client change.', payload['content'])
        self.assertNotIn('justrust-update', payload['content'])
        attachment, = payload['attachments']
        self.assertEqual((attachment['id'], attachment['filename']), (0, filename))
        self.assertIn('check: 149 ms to 102 ms', attachment['description'])
        self.assertEqual('Scaled race' in attachment['description'], filename == assets.MP4)
        self.assertEqual(self.release['body'].count('<!-- justrust-visual:start -->'), 1)
        self.assertIn(f'<!-- justrust-discord-message:{TAG}:123 -->', self.release['body'])
        self.assertIsNone(discord.announce_release(**self.args))
        self.send.assert_called_once()

    def test_native_still_and_no_replay(self):
        self.stage()
        self.assert_native(assets.PNG, 'image/png')

    def test_native_movie_not_duplicate_tiles(self):
        self.stage(movie=True)
        self.args['webhook_url'] += '&wait=false'
        self.assert_native(assets.MP4, 'video/mp4')

    @unittest.skipUnless(shutil.which('ffmpeg'), 'install ffmpeg for the integrated render')
    def test_real_renderer_publish_announce_and_replay(self):
        try:
            import PIL  # noqa: F401
        except ModuleNotFoundError:
            self.skipTest('install Pillow for the integrated render')
        publisher.run(TAG, self.output, publish=True)
        self.assert_native(assets.MP4, 'video/mp4')
        publisher.run(TAG, self.output, publish=True)
        self.gh.run.assert_called_once()
        self.assertEqual(sum(call.kwargs.get('method') == 'PATCH' for call in self.api.call_args_list), 2)

    def test_preview_never_posts_and_resume_uses_only_canonical_links(self):
        self.stage(movie=True)
        with mock.patch('sys.argv', ['notify', '--preview', '--tag', TAG, '--repository', assets.REPOSITORY]):
            self.assertEqual(discord.main(), 0)
        self.assertIn('"filename": "justrust-update.mp4"', self.stdout.getvalue())
        self.send.assert_not_called()
        self.api.assert_called_once()
        with mock.patch.dict(os.environ, {'JUSTRUST_RELEASE_VISUAL_DIR': ''}):
            card, = discord.announcement_media(assets.REPOSITORY, TAG, self.release)['embeds']
        self.assertEqual(card['image']['url'], f'{assets.WEB}/download/{TAG}/{assets.PNG}')
        self.assertEqual(card['url'], f'{assets.WEB}/download/{TAG}/{assets.MP4}')

    def test_untrusted_release_and_partial_or_changed_upload_fall_back_to_text(self):
        self.stage(movie=True)
        media = discord.announcement_media
        self.assertEqual(media('other/repo', TAG, self.release), {})
        self.assertEqual(media(assets.REPOSITORY, TAG + '-rc', self.release), {})
        body = self.release['body']
        png, movie = self.release['assets']
        for change in ({'draft': True}, {'prerelease': True}, {'url': 'invalid'}, {'published_at': None},
                       {'body': NOTES}, {'body': body + body}, {'body': body.replace('102 ms', '2 ms')},
                       {'assets': [png]}, {'assets': [movie]}, {'assets': [png, png, movie]},
                       {'assets': [png, dict(movie, size=assets.MAX_BYTES + 1)]},
                       {'assets': [png, dict(movie, state='starter')]},
                       {'assets': [dict(png, digest='sha256:' + '0' * 64), movie]},
                       {'assets': [png, dict(movie, browser_download_url='https://other.test/file')]}):
            with self.subTest(change=change):
                self.assertEqual(media(assets.REPOSITORY, TAG, {**self.release, **change}), {})
        (self.output / assets.MP4).unlink()
        (self.output / assets.MP4).symlink_to(self.output / assets.PNG)
        self.assertEqual(media(assets.REPOSITORY, TAG, self.release), {})
        self.send.assert_not_called()

    def test_rejected_upload_can_send_text_but_uncertain_outcome_is_never_retried(self):
        self.stage()
        self.send.side_effect = [urllib.error.HTTPError(WEBHOOK, 413, '', {}, io.BytesIO()),
                                 io.BytesIO(b'{"id":"123"}')]
        self.assertEqual(discord.announce_release(**self.args), '123')
        retry = json.loads(self.send.call_args.args[0].data)
        self.assertEqual(set(retry), {'allowed_mentions', 'content'})
        self.assertEqual(self.send.call_count, 2)
        for error in (TimeoutError(), urllib.error.HTTPError(WEBHOOK, 502, '', {}, io.BytesIO())):
            self.send.reset_mock()
            self.send.side_effect = error
            with self.assertRaises(type(error)):
                discord.post_to_discord(webhook_url=WEBHOOK, content='notes',
                                        attachment=assets.Attachment(assets.PNG, 'alt', b'png'))
            self.send.assert_called_once()
            if hasattr(error, 'close'):
                error.close()

    def test_rejected_link_preview_retries_with_only_text_once(self):
        self.stage()
        self.send.side_effect = [urllib.error.HTTPError(WEBHOOK, 400, '', {}, io.BytesIO()),
                                 io.BytesIO(b'{"id":"123"}')]
        with mock.patch.dict(os.environ, {'JUSTRUST_RELEASE_VISUAL_DIR': ''}):
            self.assertEqual(discord.announce_release(**self.args), '123')
        first, second = [json.loads(call.args[0].data) for call in self.send.call_args_list]
        self.assertTrue(first.pop('embeds'))
        self.assertEqual(first, second)
        self.assertEqual(set(second), {'content', 'allowed_mentions'})


class WorkflowTests(unittest.TestCase):
    def test_visuals_are_optional_and_use_only_trusted_code_after_release(self):
        workflow = Path(__file__).resolve().parents[1] / '.github/workflows/discord-release.yml'
        source = workflow.read_text(encoding='utf-8')
        before, checks = source.split('      - name: Check release visuals')
        checks, upload = checks.split('      - name: Publish verified release visuals')
        upload, post = upload.split('      - name: Post release notes if not already announced')
        self.assertIn('github.event.workflow_run.head_repository.full_name == github.repository', before)
        self.assertIn('ref: refs/heads/${{ github.event.repository.default_branch }}', before)
        self.assertIn('persist-credentials: false', before)
        self.assertIn("github.run_attempt == '1'", checks)
        self.assertIn('github.event.workflow_run.run_attempt == 1', checks)
        self.assertNotIn('inputs.', checks + upload)
        self.assertNotIn('GH_TOKEN', checks)
        self.assertNotIn('DISCORD_RELEASE_WEBHOOK', before + checks + upload)
        for step in (checks, upload):
            self.assertIn('continue-on-error: true', step)
            self.assertIn('timeout-minutes:', step)
        self.assertIn("steps.visual_checks.outcome == 'success'", upload)
        self.assertIn("steps.publish_visuals.outcome == 'success'", post)
        self.assertIn('JUSTRUST_RELEASE_VISUAL_DIR:', post)
        self.assertIn('DISCORD_RELEASE_WEBHOOK:', post)


if __name__ == '__main__':
    unittest.main()
