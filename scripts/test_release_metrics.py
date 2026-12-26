import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

if __package__:
    from . import release_metrics as metrics
else:
    import release_metrics as metrics


TAG = "v0.1.133"


class ReleaseMetricsTests(unittest.TestCase):
    def setUp(self):
        self.recipe = metrics.load_recipe(TAG)
        self.row = self.recipe["metrics"][0]

    def test_edit_warming_evidence(self):
        recipe = self.recipe
        self.assertEqual(recipe["evidence"], "e608507e757457c7980f223b6ab5a4d9e9ad9130")
        self.assertEqual(recipe["title"], "Foreground wait after a Mac edit")
        self.assertEqual(recipe["method"], "Local Apple Silicon · rustup · AC power · opt-in")
        self.assertEqual((recipe["before"], recipe["after"]), ("Cache warming off", "Cache warming on"))
        self.assertEqual((recipe["statistic"], recipe["runs"], recipe["unit"]), ("median", 5, "ms"))
        self.assertEqual([
            (row["label"], row["before"], row["after"], metrics.multiple(row, recipe["unit"]))
            for row in recipe["metrics"]
        ], [
            ("check", 149, 102, "1.46× faster"),
            ("build", 204, 164, "1.24× faster"),
            ("test --release", 467, 322, "1.45× faster"),
        ])

    def test_labels_and_rounding(self):
        self.assertEqual(metrics.value(149.0, "ms"), "149 ms")
        self.assertEqual(metrics.value(0.000001, "s"), "0.000001 s")
        with self.assertRaises(ValueError):
            metrics.value(149, "<ms>")
        with self.assertRaises(ValueError):
            metrics.multiple(self.row, "unknown")
        for old, new, unit, expected in (
            (10, 13, "µs", "1.3× slower"), (201, 200, "s", "1.01× faster"),
            (30, 60, "fps", "2× throughput"), (3, 1, "ops/s", "0.333× throughput"),
            (100, 80, "MiB", "0.8× baseline"), (2, 3, "syscalls", "1.5× baseline"),
            (1000, 1, "B", "0.001× baseline"), (10, 10.0, "ns", "1×, unchanged"),
            (1000, 1001, "ms", "≈1×"), (10000, 9999, "requests/s", "≈1×"),
        ):
            with self.subTest(old=old, new=new, unit=unit):
                self.assertEqual(metrics.multiple({"before": old, "after": new}, unit), expected)

    def test_walkthroughs_use_bounded_public_copy_and_built_in_examples_only(self):
        for tag, evidence in [('v0.1.131', '91f854ef014040356bb0a9b8db93b2eb5d34a230'),
                              ('v0.1.132', '3343f7281a5efabc41d364c4ff7cda546cf0fce7')]:
            recipe = metrics.load_recipe(tag)
            self.assertEqual(recipe['evidence'], evidence)
            self.assertEqual(recipe['graphic'], 'walkthrough')
            self.assertEqual(len(recipe['scenes']), 3)
            for change in (dict(alt='A claim of 50% faster compilation'), dict(evidence='0' * 40),
                           dict(scenes=[]), dict(scenes=recipe['scenes'][:2]), dict(metrics=[]),
                           dict(poster=None), dict(title='@everyone'), dict(alt='x' * 421)):
                with self.subTest(change=change), self.assertRaises(ValueError):
                    metrics.validate(dict(recipe, **change))
            for bad in (dict(art='../../private'), dict(art='https://example.org'),
                        dict(example='cat file'), dict(example=['show']), dict(headline='x' * 19),
                        dict(detail='one\ntwo\nthree'), dict(detail='12x faster'), dict(detail='@name'),
                        dict(headline='notes\n'), dict(detail='ghp_not_a_real_key')):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    metrics.validate(dict(recipe, scenes=[dict(recipe['poster'], **bad)] * 3))

    def test_supported_units_and_samples(self):
        for unit in metrics.TIMES + metrics.RATES + metrics.COSTS:
            metrics.validate(dict(self.recipe, unit=unit, graphic="bars", metrics=[self.row]))
        metrics.validate(dict(self.recipe, unit="fps", runs=1, statistic="single"))
        for statistic in ("peak", "mean", "p95", "p99"):
            metrics.validate(dict(self.recipe, runs=999_999, statistic=statistic))

    def test_invalid_fields_and_samples(self):
        for key in self.recipe:
            with self.subTest(missing=key), self.assertRaises(ValueError):
                metrics.validate({k: v for k, v in self.recipe.items() if k != key})
        for key, bad in {
            "runs": [0, 1, True, 2.5, 1_000_000], "statistic": ["single", "best", None],
            "evidence": [None, "abc123", "A" * 40, "g" * 40, "0" * 40, "https://example.org"],
            "unit": ["GiB", "ms/op", []], "graphic": ["pie", 1], "multiple": ["2×"],
            "title": ["", "x" * 37, " check"], "method": ["too short", "a " * 24 + "b"],
            "before": ["b" * 21], "after": ["CACHE WARMING  OFF", "a" * 21],
        }.items():
            for value in bad:
                with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                    metrics.validate({**self.recipe, key: value})

    def test_public_copy_only(self):
        for text in ("<b>check", "@everyone", "`code`", "../check", r"C:\work", "site.com",
                     "sk-credential", "Bearer abc", "line\nbreak", "1.5x faster", "4 ×", "X 3"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                metrics.validate(dict(self.recipe, title=text))

    def test_invalid_rows_and_global_scale(self):
        row = self.row
        for rows in (None, [], [row] * 4, [False], [{"label": "check"}], [dict(row, speedup=2)],
                     [dict(row, unit="ms")], [dict(row, label="x" * 19)], [dict(row, label="2X")],
                     [row, dict(row, label="CHECK")],
                     [row, dict(row, label="build", before=200000, after=200000)]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                metrics.validate(dict(self.recipe, metrics=rows))

    def test_invalid_measurements(self):
        for number in (0, -1, True, "2", None, 10**9, 1.1234567, 1e-7, float("nan"), float("inf")):
            with self.subTest(number=number), self.assertRaises(ValueError):
                metrics.validate(dict(self.recipe, metrics=[dict(self.row, after=number)]))

    def test_only_stable_tags(self):
        for tag in (None, "../v1.0.0", "1.0.0", "v00.1.0", "v1.01.0", "v1.0.00", "v1.2.٣",
                    "v1.0.0-rc.1", "v1.2.3+build", "v1.2.3\n", "v1.2.3.json"):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                metrics.load_recipe(tag)

    def test_missing_vs_invalid_file_and_duplicate_json_keys(self):
        with TemporaryDirectory() as root, patch.object(metrics, "ROOT", Path(root)):
            self.assertIsNone(metrics.load_recipe(TAG))
            path = Path(root) / "changelog" / "visuals" / f"{TAG}.json"
            path.parent.mkdir(parents=True)
            valid = json.dumps(self.recipe)
            path.write_text(valid, encoding="utf-8")
            self.assertEqual(metrics.load_recipe(TAG), self.recipe)
            self.assertIsNone(metrics.load_recipe("v1.2.3"))
            for content in ("{", "null", "[]", " " * 8192 + valid, '{"runs":5,' + valid[1:],
                            valid.replace('"label":', '"label":"hidden","label":', 1),
                            valid.replace("149", "149.00000000000000001"),
                            valid.replace("149", "NaN"), valid.replace("149", "1e900")):
                path.write_text(content, encoding="utf-8")
                with self.assertRaises(ValueError):
                    metrics.load_recipe(TAG)

    def test_rejects_symlinks_including_directories(self):
        for depth in range(3):
            with self.subTest(depth=depth), TemporaryDirectory() as root:
                path = Path(root) / "changelog" / "visuals" / f"{TAG}.json"
                link = (path, path.parent, path.parent.parent)[depth]
                link.parent.mkdir(parents=True, exist_ok=True)
                target = Path(root) / "other"
                if depth == 0:
                    target.write_text(json.dumps(self.recipe), encoding="utf-8")
                link.symlink_to(target, target_is_directory=bool(depth))
                with patch.object(metrics, "ROOT", Path(root)), self.assertRaises(ValueError):
                    metrics.load_recipe(TAG)


if __name__ == "__main__":
    unittest.main()
