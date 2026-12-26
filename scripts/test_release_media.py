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
RACE = 'Watch the scaled race (10 s, MP4)'
LEGACY = 'Watch the scaled race (5 s, MP4)'
UPDATE = 'Watch the illustrated update (10 s, MP4)'
POSTER = {'title': 'What changed', 'image': {'url': 'attachment://justrust-update.png'}}
BASE = f'{assets.WEB}/download/{TAG}'


def multipart_parts(data, content_type):
    wire = f'Content-Type: {content_type}\r\n\r\n'.encode() + data
    return list(BytesParser(policy=default).parsebytes(wire).iter_parts())


class DeliveryTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.output = root / 'review'
        self.enterContext(mock.patch.dict(os.environ, {
            'GH_TOKEN': 'offline', 'JUSTRUST_RELEASE_VISUAL_DIR': str(self.output),
            'PATH': os.environ.get('PATH', os.defpath),
        }, clear=True))
        self.stdout = self.enterContext(mock.patch('sys.stdout', io.StringIO()))
        self.stderr = self.enterContext(mock.patch('sys.stderr', io.StringIO()))
        self.site = self.enterContext(mock.patch('http.client.HTTPSConnection', side_effect=TimeoutError))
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

    def stage(self, title=''):
        self.output.mkdir()
        if title == UPDATE:
            block = visuals.markdown(TAG, None, ['Useful client change.'])
        else:
            recipe = visuals.load_recipe(TAG)
            block = visuals.markdown(TAG, recipe if title else dict(recipe, graphic='bars'), [])
            if title == LEGACY:
                block = block.replace(RACE, LEGACY)
        self.release['body'] += '\n' + block
        (self.output / 'release.md').write_text(block)
        names = [assets.PNG, assets.MP4] if title else [assets.PNG]
        for name in names:
            (self.output / name).write_bytes(b'\x00\r\n\xff' + name.encode() + b'\n')
        self.upload(['gh', 'release', 'upload', TAG, *names, '--repo', 'fixture'], cwd=self.output)

    def gallery(self, count):
        cards = [{'slug': f'perf-case-{i}', 'title': '😀' * 80, 'description': 'x' * 380,
                  'sha256': 'a' * 64} for i in range(count)]
        index = {'schema': 1, 'releases': {'justrust': {TAG: cards}}}
        self.site.side_effect = None
        response = self.site.return_value.getresponse.return_value
        response.status = 200
        response.read.return_value = json.dumps(index).encode()
        return discord.gallery_embeds(index, TAG)

    def assert_native(self, video_label='', gallery=()):
        self.assertEqual(discord.announce_release(**self.args), '123')
        request, = self.send.call_args.args
        self.assertEqual(request.get_method(), 'POST')
        self.assertEqual(request.full_url, WEBHOOK + '&wait=true')
        content_type = request.get_header('Content-type')
        self.assertTrue(content_type.startswith('multipart/form-data; boundary='))
        meta, *files = multipart_parts(request.data, content_type)
        self.assertEqual(meta.get_param('name', header='content-disposition'), 'payload_json')
        self.assertEqual(meta.get_content_type(), 'application/json')
        alt = (self.output / 'release.md').read_text().split('![')[1].split('](')[0]
        expected = [(assets.PNG, 'image/png', alt)]
        if video_label:
            expected.insert(0, (assets.MP4, 'video/mp4', f'{video_label}. {alt}'))
        metadata = []
        self.assertEqual(len(files), len(expected))
        for i, (file, (filename, mime, description)) in enumerate(zip(files, expected)):
            self.assertEqual(file.get_param('name', header='content-disposition'), f'files[{i}]')
            self.assertEqual((file.get_filename(), file.get_content_type()), (filename, mime))
            self.assertEqual(file.get_payload(decode=True), (self.output / filename).read_bytes())
            metadata.append({'id': i, 'filename': filename, 'description': description})
        payload = json.loads(meta.get_payload(decode=True))
        measured = video_label in ('Scaled race (5 s)', 'Scaled race (10 s)')
        poster = dict(POSTER, title='Measured results') if measured else POSTER
        self.assertEqual(payload, {
            'content': f'## justrust {TAG}\n{NOTES}<{self.release["html_url"]}>',
            'allowed_mentions': {'parse': []}, 'embeds': [poster, *gallery], 'attachments': metadata,
        })
        self.assertEqual(self.release['body'].count('<!-- justrust-visual:start -->'), 1)
        self.assertIn(f'<!-- justrust-discord-message:{TAG}:123 -->', self.release['body'])
        self.assertIsNone(discord.announce_release(**self.args))
        self.send.assert_called_once()

    def test_native_still_and_no_replay(self):
        self.stage()
        self.assert_native()

    def test_native_movie_and_embedded_poster_on_one_message(self):
        self.stage(RACE)
        self.args['webhook_url'] += '&wait=false'
        self.assert_native('Scaled race (10 s)')

    def test_legacy_race_keeps_its_duration_with_reviewed_cards(self):
        self.stage(LEGACY)
        self.release['body'] = NOTES + self.release['body'][len(NOTES):].replace('\n', '\r\n')
        self.assert_native('Scaled race (5 s)', self.gallery(2))

    def test_illustrated_clip_and_poster_reserve_room_in_full_gallery(self):
        self.stage(UPDATE)
        self.assert_native('Illustrated update (10 s)', self.gallery(10)[:9])

    def test_verification_failure_keeps_independent_reviewed_cards(self):
        self.stage(UPDATE)
        gallery = self.gallery(2)
        (self.output / assets.MP4).write_bytes(b'changed bytes')
        self.assertEqual(discord.announcement_media(assets.REPOSITORY, TAG, self.release), {'embeds': gallery})

    @unittest.skipUnless(shutil.which('ffmpeg'), 'install ffmpeg for the integrated render')
    def test_real_renderer_publish_announce_and_replay(self):
        try:
            import PIL  # noqa: F401
        except ModuleNotFoundError:
            self.skipTest('install Pillow for the integrated render')
        publisher.run(TAG, self.output, publish=True)
        self.assert_native('Scaled race (10 s)')
        publisher.run(TAG, self.output, publish=True)
        self.gh.run.assert_called_once()
        self.assertEqual(sum(call.kwargs.get('method') == 'PATCH' for call in self.api.call_args_list), 2)

    def test_preview_prints_only_native_metadata_and_reviewed_embeds_without_writes(self):
        self.stage(UPDATE)
        gallery = self.gallery(1)
        with mock.patch('sys.argv', ['notify', '--preview', '--tag', TAG, '--repository', assets.REPOSITORY]):
            self.assertEqual(discord.main(), 0)
        preview = self.stdout.getvalue()
        alt = f'justrust {TAG}. What changed: Useful client change.'
        self.assertEqual(json.loads(preview[preview.index('{'):]), {
            'embeds': [POSTER, *gallery], 'attachments': [
                {'id': 0, 'filename': assets.MP4, 'description': f'Illustrated update (10 s). {alt}'},
                {'id': 1, 'filename': assets.PNG, 'description': alt},
            ],
        })
        self.assertNotIn('offline', preview)
        self.send.assert_not_called()
        self.api.assert_called_once()

    def test_no_local_render_links_only_matching_canonical_video_titles(self):
        self.stage(UPDATE)
        for title in (UPDATE, LEGACY, RACE):
            with self.subTest(title=title):
                release = dict(self.release, body=self.release['body'].replace(UPDATE, title))
                self.assertEqual(assets.discord_media(assets.REPOSITORY, TAG, release, None), {'embeds': [{
                    'title': title, 'image': {'url': f'{BASE}/{assets.PNG}'}, 'url': f'{BASE}/{assets.MP4}',
                }]})
        body = self.release['body']
        duplicate = f'[{LEGACY}]({BASE}/{assets.MP4})\n<!-- justrust-visual:end'
        for invalid in (body.replace(UPDATE, 'Watch the scaled race (20 s, MP4)'),
                        body.replace(UPDATE, 'Watch the illustrated update (5 s, MP4)'),
                        body.replace(UPDATE, 'Ignore tags'),
                        body.replace(f'{BASE}/{assets.MP4}', 'https://other.test/file'),
                        body.replace('<!-- justrust-visual:end', duplicate)):
            release = dict(self.release, body=invalid)
            self.assertEqual(assets.discord_media(assets.REPOSITORY, TAG, release, None), {})
        self.send.assert_not_called()

    def test_no_local_still_links_only_to_release(self):
        self.stage()
        self.assertEqual(assets.discord_media(assets.REPOSITORY, TAG, self.release, None), {'embeds': [{
            'title': f'justrust {TAG}', 'image': {'url': f'{BASE}/{assets.PNG}'}, 'url': self.release['html_url'],
        }]})

    def test_untrusted_release_and_partial_or_changed_upload_fall_back_to_text(self):
        self.stage(RACE)
        media = discord.announcement_media
        self.assertEqual(media('other/repo', TAG, self.release), {})
        self.assertEqual(media(assets.REPOSITORY, TAG + '-rc', self.release), {})
        body = self.release['body']
        png, movie = self.release['assets']
        for change in ({'draft': True}, {'prerelease': True}, {'url': 'invalid'}, {'published_at': None},
                       {'body': NOTES}, {'body': body + body}, {'body': body.replace('102 ms', '2 ms')},
                       {'assets': [png]}, {'assets': [movie]}, {'assets': [png, png, movie]},
                       {'assets': [png, dict(movie, size=1)]},
                       {'assets': [png, dict(movie, size=assets.MAX_BYTES + 1)]},
                       {'assets': [png, dict(movie, state='starter')]},
                       {'assets': [dict(png, digest='sha256:' + '0' * 64), movie]},
                       {'assets': [png, dict(movie, digest='sha256:' + '0' * 64)]},
                       {'assets': [png, dict(movie, browser_download_url='https://other.test/file')]}):
            with self.subTest(change=change):
                self.assertEqual(media(assets.REPOSITORY, TAG, {**self.release, **change}), {})
        (self.output / assets.MP4).unlink()
        (self.output / assets.MP4).symlink_to(self.output / assets.PNG)
        self.assertEqual(media(assets.REPOSITORY, TAG, self.release), {})
        self.send.assert_not_called()

    def test_rejected_mixed_upload_falls_back_to_text_only_once(self):
        self.stage(UPDATE)
        self.gallery(1)
        self.send.side_effect = [urllib.error.HTTPError(WEBHOOK, 413, '', {}, io.BytesIO()),
                                 io.BytesIO(b'{"id":"123"}')]
        self.assertEqual(discord.announce_release(**self.args), '123')
        first, second = [call.args[0] for call in self.send.call_args_list]
        meta, video, poster = multipart_parts(first.data, first.get_header('Content-type'))
        self.assertEqual([video.get_filename(), poster.get_filename()], [assets.MP4, assets.PNG])
        content = json.loads(meta.get_payload(decode=True))['content']
        self.assertEqual(json.loads(second.data), {'content': content, 'allowed_mentions': {'parse': []}})
        self.assertIsNone(discord.announce_release(**self.args))
        self.assertEqual(self.send.call_count, 2)

    def test_failed_text_retry_does_not_replay_media_or_record_delivery(self):
        self.stage(UPDATE)
        self.send.side_effect = [urllib.error.HTTPError(WEBHOOK, 403, '', {}, io.BytesIO()) for _ in range(2)]
        with self.assertRaises(urllib.error.HTTPError) as raised:
            discord.announce_release(**self.args)
        raised.exception.close()
        self.assertEqual(self.send.call_count, 2)
        self.assertNotIn(discord.announcement_marker(TAG), self.release['body'])

    def test_uncertain_outcome_is_never_retried_or_marked(self):
        self.stage(UPDATE)
        for outcome, expected in ((TimeoutError(), TimeoutError),
                                  (urllib.error.HTTPError(WEBHOOK, 502, '', {}, io.BytesIO()), urllib.error.HTTPError),
                                  (urllib.error.HTTPError(WEBHOOK, 429, '', {}, io.BytesIO()), urllib.error.HTTPError),
                                  (io.BytesIO(b'{}'), RuntimeError), (io.BytesIO(b'null'), RuntimeError),
                                  (io.BytesIO(b'{'), json.JSONDecodeError)):
            self.send.reset_mock()
            self.send.side_effect = [outcome]
            with self.subTest(outcome=outcome), self.assertRaises(expected):
                discord.announce_release(**self.args)
            self.send.assert_called_once()
            self.assertNotIn(discord.announcement_marker(TAG), self.release['body'])
            if hasattr(outcome, 'close'):
                outcome.close()

    def test_delivery_diagnostics_never_echo_response_bodies_or_webhook_tokens(self):
        self.stage(UPDATE)
        hook = 'https://discord.test/webhooks/fixture-only'
        with mock.patch.dict(os.environ, {'DISCORD_RELEASE_WEBHOOK': hook}), mock.patch(
            'sys.argv', ['notify', '--tag', TAG, '--repository', assets.REPOSITORY]
        ):
            for error in (urllib.error.URLError(hook), TimeoutError(hook),
                          urllib.error.HTTPError(hook, 502, hook, {}, io.BytesIO(hook.encode()))):
                self.send.side_effect = error
                self.assertEqual(discord.main(), 1)
            self.send.side_effect = [io.BytesIO(json.dumps({'id': hook}).encode())]
            with mock.patch.object(discord, 'mark_release_announced', side_effect=RuntimeError(hook)):
                self.assertEqual(discord.main(), 0)
        self.assertNotIn('fixture-only', self.stdout.getvalue() + self.stderr.getvalue())
        self.assertIn('HTTP 502', self.stderr.getvalue())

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


class MultipartTests(unittest.TestCase):
    poster = assets.Attachment(assets.PNG, 'Poster alt', b'png')
    video = assets.Attachment(assets.MP4, 'Clip alt', b'mp4')
    existing = '1234567890123456789'

    def test_edit_keeps_existing_ids_and_payload_without_reupload_or_renumbering(self):
        retained = [self.existing, '1123456789012345678']
        payload = {'embeds': [POSTER, {'title': 'Unrelated card'}],
                   'allowed_mentions': {'parse': [], 'replied_user': False}}
        original = deepcopy(payload)
        for uploads in ([self.poster], [self.video, self.poster]):
            meta, *files = multipart_parts(*discord.multipart(payload, uploads, retained=retained))
            self.assertEqual(payload, original)
            metadata = [{'id': item} for item in retained]
            metadata.extend({'id': i, 'filename': item.name, 'description': item.description}
                            for i, item in enumerate(uploads))
            self.assertEqual(json.loads(meta.get_payload(decode=True)), {**original, 'attachments': metadata})
            self.assertEqual(len(files), len(uploads))
            for i, part in enumerate(files):
                self.assertEqual(part.get_param('name', header='content-disposition'), f'files[{i}]')
                self.assertEqual(part.get_payload(decode=True), uploads[i].data)

    def test_invalid_duplicate_and_excess_retained_ids_are_rejected(self):
        ids = [str(int(self.existing) + i) for i in range(9)]
        discord.multipart({}, [self.poster], retained=ids)
        for invalid in (ids, [self.existing] * 2, [int(self.existing)], ['123'], ['0' * 18],
                        ['../123456789012345678'], [str(2**64)], [self.existing + '\n'], self.existing):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                discord.multipart({}, [self.video, self.poster], retained=invalid)

    def test_reject_duplicate_unknown_or_unbounded_new_files(self):
        too_large = b'x' * (assets.MAX_BYTES + 1)
        assets.native_media('alt', '', {assets.PNG: too_large[1:]})
        bad = [self.poster._replace(name='../justrust-update.png'), self.poster._replace(name='x"\r\nHeader: y'),
               self.poster._replace(data=b''), self.video._replace(data=too_large), self.poster._replace(data='text'),
               self.poster._replace(description='😀' * 513)]
        for items in ([], [self.poster] * 2, [self.video, self.poster, self.video], *([item] for item in bad)):
            with self.assertRaises(ValueError):
                discord.multipart({}, items)
        with self.assertRaises(ValueError):
            assets.native_media('alt', '', {assets.PNG: too_large})

    def test_native_media_demands_a_poster_and_exact_clip_label_and_file_pair(self):
        still = {assets.PNG: b'png'}
        pair = {**still, assets.MP4: b'mp4'}
        for label, files in (('', {}), ('', pair), ('Scaled race (10 s)', still), ('Scaled race (8 s)', pair),
                             ('Illustrated update (10 s)', {assets.MP4: b'mp4'}), ('', {**still, 'extra': b'other'})):
            with self.subTest(label=label, files=files), self.assertRaises(ValueError):
                assets.native_media('alt', label, files)
        for alt in ('', '@everyone', 'x\nline', '😀' * 451):
            with self.assertRaises(ValueError):
                assets.native_media(alt, '', still)

    def test_multipart_bounds_embed_count_and_all_text_in_utf16_units(self):
        embeds = [{'description': '😀' * 1999}, {'description': 'x' * 1998, 'fields': [{'name': 'n', 'value': 'v'}],
                                               'author': {'name': 'a'}, 'footer': {'text': 'f'}}]
        discord.multipart({'embeds': embeds}, [self.poster])  # Exactly 6000 UTF-16 units.
        for oversized in ([POSTER] * 11, [*embeds, {'title': 'x'}]):
            with self.assertRaises(ValueError):
                discord.multipart({'embeds': oversized}, [self.poster])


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
