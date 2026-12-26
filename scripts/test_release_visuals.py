"""Offline rendering, geometry, announcement copy and real encoder checks."""
from __future__ import annotations

import io
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

if __package__:
    from . import release_visuals as visuals
else:
    import release_visuals as visuals

try:
    from PIL import Image, ImageChops, ImageStat
except ModuleNotFoundError:
    Image = None
else:
    if __package__:
        from . import release_ink as ink, release_motion as motion
    else:
        import release_ink as ink
        import release_motion as motion


TAG = 'v0.1.133'
NOTES_TAG = 'v0.1.130'
PNG, MP4 = 'justrust-update.png', 'justrust-update.mp4'
ROOT = 'https://github.com/1jehuang/justrust'


class CopyTests(unittest.TestCase):
    def test_highlights_prefer_complete_curated_points(self):
        notes = f'''Ignore the introduction.
## Highlights
- Check `C++` and Rust
  on the same machine.
- Check C++ and Rust on the same machine.
<!-- hidden
- hidden too -->
- Improve diagnostics by @reviewer in {ROOT}/pull/23
```sh
- ignore this example
```
* Preserve `--release`.
* Not enough room.
## Installation
- Not a change.
'''
        self.assertEqual(visuals.highlights(notes), [
            'Check C++ and Rust on the same machine.', 'Improve diagnostics', 'Preserve --release.',
        ])
        self.assertEqual(visuals.highlights('Repair a socket race.'), ['Repair a socket race.'])

    def test_unusable_notes_and_exaggerated_prose_do_not_make_a_chart(self):
        for text in ('', '@everyone', '<b>tag</b>', 'release v1.0.0', 'foo [label](url)', 'Bearer key',
                     'See https://example.org', 'A 3x speedup', '40% faster', 'a' * 116, 'ghp_fixture',
                     'word ' * 30, 'Ignore &lt;markup&gt;',
                     '<!-- jcode-platform-availability:start -->\n- Linux\n<!-- jcode-platform-availability:end -->'):
            with self.subTest(text=text), self.assertRaises(ValueError):
                visuals.highlights(text)

    def test_keep_complete_client_and_bootstrap_changes(self):
        # These used to leave v0.1.115, .116 and .119 without any eligible point.
        points = ['Reserve memory across concurrent Kani runs; exhaustive tests for fixed-domain depcache proofs',
                  'Default cross-platform hosted clients to direct transport and route explicit Wasm builds '
                  'with checked artifact return']
        self.assertEqual(visuals.highlights('\n'.join('- ' + p for p in points)), points)
        self.assertTrue(visuals.discord.is_client_change([{'filename': 'ci/install-published-client.py'}]))
        self.assertFalse(visuals.discord.is_client_change([{'filename': 'ci/test-install-published-client.py'}]))

    def test_figure_is_not_a_highlight_or_announcement(self):
        recipe = visuals.load_recipe(TAG)
        block = visuals.markdown(TAG, recipe, [])
        self.assertIn('Cache warming off vs Cache warming on', block)
        self.assertIn('check: 149 ms to 102 ms (1.46× faster)', block)
        self.assertIn('median of 5 runs per side', block)
        self.assertIn(f'{ROOT}/commit/{recipe["evidence"]}', block)
        self.assertIn(f'{ROOT}/releases/download/{TAG}/{MP4}', block)
        notes = visuals.discord.release_notes_for_discord
        self.assertEqual(notes(block), '')
        self.assertEqual(notes('First\r\n' + block.replace('\n', '\r\n') + 'Second').split(), ['First', 'Second'])

    def test_cli_cannot_replace_measurements_or_invent_them(self):
        for args in (['--tag', TAG, '--highlights', 'file'], ['--tag', 'v0.1.132', '--highlights', 'file'],
                     ['--tag', NOTES_TAG], ['--tag', '../v1.2.3']):
            with self.subTest(args=args), mock.patch('sys.stderr', io.StringIO()), self.assertRaises(SystemExit):
                visuals.main(['--output', 'unused', *args])


@unittest.skipUnless(Image, 'install Pillow to exercise release artwork')
class ArtworkTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.out = self.root / 'review'
        self.recipe = visuals.load_recipe(TAG)
        self.enterContext(mock.patch('sys.stdout', io.StringIO()))

    def assert_poster(self):
        with Image.open(self.out / PNG) as image:
            self.assertEqual((image.format, image.mode, image.size), ('PNG', 'L', (1280, 720)))
            darkest, lightest = image.getextrema()
            self.assertLess(darkest, 32)
            self.assertEqual(lightest, 255)
            self.assertFalse(image.info)

    def test_ordinary_tag_uses_shipped_client_subjects_not_release_metadata(self):
        base = f'**Full Changelog**: {ROOT}/compare/v0.1.129...{NOTES_TAG}\n'
        release = {'body': base + visuals.markdown(NOTES_TAG, None, ['Do not repeat an old picture.'])}
        changes = {'status': 'ahead', 'total_commits': 2, 'commits': [
            {'sha': 'one', 'commit': {'message': 'fix: show better errors'}},
            {'sha': 'two', 'commit': {'message': 'Try an unpublished compiler'}},
        ]}
        with mock.patch.object(visuals.discord, 'github_request', side_effect=[
            changes, {'files': [{'filename': 'toolchain/rustc/file.rs'}]}, {'files': [{'filename': 'src/remote.rs'}]},
        ]), mock.patch.object(ink, 'movie', side_effect=lambda path, frames: path.write_bytes(b'clip')) as movie:
            visuals.render_release(NOTES_TAG, self.out, release, 'fixture')
        movie.assert_called_once()
        self.assertEqual(movie.call_args.args[0].name, MP4)
        frame = next(movie.call_args.args[1])
        self.assertEqual((frame.mode, frame.size), ('L', ink.SIZE))
        self.assertEqual({p.name for p in self.out.iterdir()}, {PNG, MP4, 'release.md'})
        self.assert_poster()
        self.assertEqual((self.out / 'release.md').read_text(),
                         visuals.markdown(NOTES_TAG, None, ['Show better errors']))
        self.assertIn('Watch the illustrated update', (self.out / 'release.md').read_text())

    def test_public_walkthroughs_use_real_examples_and_do_not_infer_measurements(self):
        for tag in ('v0.1.131', 'v0.1.132'):
            recipe = visuals.load_recipe(tag)
            self.assertEqual(recipe['graphic'], 'walkthrough')
            with mock.patch.object(visuals.discord, 'github_request') as api, \
                    mock.patch.object(ink, 'movie') as movie:
                visuals.render_release(tag, self.root / tag, {'body': 'unrelated copy'}, 'fixture')
            api.assert_not_called()
            poster = self.root / tag / PNG
            block = (self.root / tag / 'release.md').read_text()
            self.assertIn(f'{ROOT}/commit/{recipe["evidence"]}', block)
            self.assertIn(recipe['alt'], block)
            self.assertIn('Watch the illustrated update (10 s, MP4)', block)
            for term in ('Measurements', 'scaled race', 'unrelated copy'):
                self.assertNotIn(term, block)
            self.assertEqual(visuals.discord.release_notes_for_discord(block), '')
            with Image.open(poster) as still:
                self.assertEqual(still.size, ink.SIZE)
                self.assertFalse(still.info)
                self.assertIsNone(ImageChops.difference(still, motion.poster(tag, recipe)).getbbox())
            for step in recipe['scenes']:
                art = step['art']
                self.assertIsNotNone(ImageChops.difference(motion.illustration(art, 0),
                                                          motion.illustration(art, .8)).getbbox())
            self.assertEqual(movie.call_args.args[0].name, MP4)
            self.assertEqual(next(movie.call_args.args[1]).size, ink.SIZE)

    def test_illustrated_clip_turns_pages_keeps_heading_and_finishes(self):
        tag = 'v0.1.132'
        # Sample the entire timeline at a reduced rate, including both wipes.
        with mock.patch.object(ink, 'FPS', 6):
            frames = list(motion.frames(tag, visuals.load_recipe(tag), []))
        self.assertEqual(len(frames), 60)
        title, text, art = (64, 40, 1214, 124), (70, 160, 720, 499), (749, 148, 1213, 508)
        for first in (0, 20, 40):
            page = frames[first]
            self.assertEqual(page.crop(title).tobytes(), frames[0].crop(title).tobytes())
            self.assertEqual(page.crop(text).tobytes(), frames[first+10].crop(text).tobytes())
            self.assertTrue(ImageChops.difference(page, frames[first+10]).crop(art).getbbox())
            if first:
                self.assertTrue(ImageChops.difference(page, frames[first-10]).crop(text).getbbox())
        self.assertEqual(frames[-1].getpixel((ink.RIGHT, 136)), ink.INK)

    def test_offline_preview_is_immutable_and_detects_drift(self):
        self.enterContext(mock.patch.object(ink, 'movie', side_effect=lambda path, frames: path.write_bytes(b'clip')))
        path = self.root / 'notes'
        path.write_text('- Show better errors.\n')
        args = ['--tag', NOTES_TAG, '--highlights', str(path), '--output', str(self.out)]
        with mock.patch.object(visuals.discord, 'github_request') as api:
            visuals.main(args)
            visuals.main([*args, '--check'])
            with mock.patch('sys.stderr', io.StringIO()), self.assertRaises(SystemExit):
                visuals.main(args)
            (self.out / PNG).write_bytes(b'edit')
            with mock.patch('sys.stderr', io.StringIO()), self.assertRaises(SystemExit):
                visuals.main([*args, '--check'])
        api.assert_not_called()
        self.assertEqual((self.out / PNG).read_bytes(), b'edit')

    def test_long_points_are_never_truncated_or_described_if_omitted(self):
        items = [str(i) + ' ' + ' '.join(['a' * 26] * 4) for i in range(3)]
        with mock.patch.object(ink, 'movie'):
            visuals.render(NOTES_TAG, self.out, None, items)
        self.assertEqual((self.out / 'release.md').read_text(), visuals.markdown(NOTES_TAG, None, items[:2]))

    def test_symlink_and_failed_encode_cannot_leave_partial_files(self):
        link = self.root / 'link'
        link.symlink_to(self.root, target_is_directory=True)
        with self.assertRaises(ValueError):
            visuals.render(TAG, link / 'review', self.recipe, [])
        with mock.patch.object(ink, 'movie', side_effect=OSError('encoder')), self.assertRaises(OSError):
            visuals.render_release(TAG, self.out, {}, 'fixture')
        self.assertEqual(list(self.root.iterdir()), [link])

    def test_resource_bars_share_a_linear_zero_and_keep_regressions_and_ties(self):
        rows = [{'label': label, 'before': a, 'after': b} for label, a, b in
                [('less', 40, 10), ('more', 10, 20), ('same', 20, 20)]]
        recipe = dict(self.recipe, metrics=rows, unit='MiB', graphic='bars', runs=1, statistic='single')
        with mock.patch.object(ink, 'bar', wraps=ink.bar) as bars, mock.patch.object(ink, 'movie') as movie:
            visuals.render(TAG, self.out, recipe, [])
        movie.assert_not_called()
        widths, _, better = zip(*(call.args for call in bars.call_args_list))
        self.assertEqual(widths, tuple(round(widths[0] * n / 4) for n in [4, 1, 1, 2, 2, 2]))
        self.assertEqual(better, (False, True, True, False, False, False))
        text = (self.out / 'release.md').read_text()
        self.assertNotIn(MP4, text)
        for term in ('0.25× baseline', '2× baseline', '1×, unchanged', '1 run per side'):
            self.assertIn(term, text)

    def test_round_trip_times_use_duration_or_inverse_rate_not_bar_length(self):
        for unit, times, better in [('ms', [1, .25], [False, True]), ('ops/s', [.25, 1], [True, False])]:
            recipe = dict(self.recipe, unit=unit, metrics=[dict(label='fixture', before=4, after=1)])
            _, lanes = ink.chart(TAG, recipe, race=True)
            self.assertEqual([lane[3] for lane in lanes], times)
            self.assertEqual([lane[4] for lane in lanes], better)
        _, lanes = ink.chart(TAG, self.recipe, race=True)
        self.assertEqual([x[3] for x in lanes], [n / 467 for n in (149, 102, 204, 164, 467, 322)])
        # One shared time scale keeps the measured ratios between lanes.
        periods = ink.round_trips(lanes)
        self.assertEqual(max(periods), 3)
        for period, lane in zip(periods, lanes):
            self.assertAlmostEqual(period / 3, lane[3])
        wide = ink.round_trips([(0, 1, 0, .01, True), (0, 1, 0, 1, False)])
        self.assertAlmostEqual(wide[0], .25)
        self.assertAlmostEqual(wide[1], 25)

    def test_race_bounces_between_both_walls_until_the_end(self):
        path = [ink.bounce(t, 2) for t in (0, .5, 1, 1.5, 2, 2.5)]
        self.assertEqual([x for x, _ in path], [0, .5, 1, .5, 0, .5])
        self.assertEqual([d for _, d in path], [1, 1, -1, -1, 1, 1])
        frames = list(ink.race_frames(TAG, self.recipe))
        self.assertEqual(len(frames), 600)
        self.assertIsNone(ImageChops.difference(frames[0], frames[30]).getbbox())
        for i in (*range(60, 600, 60), 599):
            self.assertIsNotNone(ImageChops.difference(frames[i], frames[i-1]).getbbox())

    @unittest.skipUnless(shutil.which('ffmpeg') and shutil.which('ffprobe'), 'install ffmpeg and ffprobe')
    def test_real_ten_second_race_keeps_moving(self):
        visuals.render_release(TAG, self.out, {}, 'fixture')
        self.assert_poster()
        self.assertEqual({p.name for p in self.out.iterdir()}, {PNG, MP4, 'release.md'})
        clip = self.out / MP4
        data = clip.read_bytes()
        self.assertLess(data.index(b'moov'), data.index(b'mdat'))
        stream, = json.loads(subprocess.check_output([
            'ffprobe', '-v', 'error', '-show_streams', '-of', 'json', str(clip),
        ], timeout=20))['streams']
        self.assertEqual((stream['codec_name'], stream['width'], stream['height'], stream['pix_fmt']),
                         ('h264', 1280, 720, 'yuv420p'))
        self.assertEqual((stream['r_frame_rate'], int(stream['nb_frames']), float(stream['duration'])),
                         ('60/1', 600, 10.0))
        raw = subprocess.check_output([
            'ffmpeg', '-v', 'error', '-ss', '9.5', '-i', str(clip), '-frames:v', '1',
            '-f', 'rawvideo', '-pix_fmt', 'gray', 'pipe:1',
        ], timeout=20)
        expected = list(ink.race_frames(TAG, self.recipe))[570]
        late = Image.frombytes('L', expected.size, raw)
        self.assertLess(ImageStat.Stat(ImageChops.difference(late, expected)).mean[0], 3)


if __name__ == '__main__':
    unittest.main()
