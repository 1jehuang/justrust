"""Offline validation for reviewed JustRust release measurements and walkthroughs."""

from __future__ import annotations

from decimal import Decimal, InvalidOperation, ROUND_HALF_UP
import json
from pathlib import Path
import re
import stat

if __package__:
    from .release_assets import STABLE_TAG
else:
    from release_assets import STABLE_TAG


ROOT = Path(__file__).resolve().parents[1]
TIMES = ("ns", "µs", "ms", "s")
RATES = ("fps", "ops/s", "requests/s", "tokens/s", "MB/s", "MiB/s", "builds/s")
COSTS = ("B", "KB", "KiB", "MB", "MiB", "GB", "GiB", "requests", "allocations",
         "instructions", "cycles", "syscalls")
_FIELDS = {"title", "method", "before", "after", "unit", "statistic", "runs", "graphic",
           "evidence", "metrics"}

# Illustrations, not recordings. Only use literal examples from the public client
# and its docs. Never accept a command, path or terminal output from a feed.
EXAMPLES = {
    "show": ("$", "justrust show RUN_ID"),
    "header": ("Diagnosis", "macOS SDK header not found"),
    "framework": ("Diagnosis", "macOS framework not found at link time"),
    "build": ("$", "justrust build --remote --locked --bin jcode \\", "  --target aarch64-apple-darwin"),
    "binary": ("Output", "target/aarch64-apple-darwin/debug/jcode"),
}


def _public_text(fields, key, maximum, minimum=1):
    # Public copy only. No markup, links, paths, secrets or hand-written multipliers.
    text = fields[key]
    if (not isinstance(text, str) or not minimum <= len(text) <= maximum
            or text != text.strip() or not re.fullmatch(r"[A-Za-z0-9 .,:'’+()&%?!·-]+", text)
            or not re.search(r"[A-Za-z0-9]", text)
            or re.search(r"\.\.|\.[a-z]{2,}\b|\b(?:www\.|sk-|bearer )|\w{40,}"
                         r"|\d *(?:x\b|times\b|%)|\bx *\d", text, re.I)):
        raise ValueError(f"Expected plain public {key} of {minimum} to {maximum} characters")
    return " ".join(text.casefold().split())


def _unit(unit: str) -> str:
    if unit not in TIMES + RATES + COSTS:
        raise ValueError("Unsupported measurement unit")
    return unit


def _measurement(number) -> Decimal:
    if type(number) not in (int, float) or not 0 < number <= 999_999_999:
        raise ValueError("Expected a positive, finite measurement up to 999999999")
    result = Decimal(str(number))
    if result.as_tuple().exponent < -6:
        raise ValueError("Use at most six decimal places")
    return result


def _walkthrough(recipe):
    if (recipe.keys() != {"graphic", "title", "alt", "evidence", "poster", "scenes"}
            or not isinstance(recipe["scenes"], list) or len(recipe["scenes"]) != 3):
        raise ValueError("Expected a poster and three illustrated steps")
    _public_text(recipe, "title", 24)
    _public_text(recipe, "alt", 420, 24)
    for scene in [recipe["poster"], *recipe["scenes"]]:
        if (not isinstance(scene, dict) or scene.keys() != {"art", "headline", "detail", "example"}
                or scene["art"] not in ("microphone", "chip", "laptop", "search", "header", "linker")
                or not isinstance(scene["example"], str) or scene["example"] not in EXAMPLES):
            raise ValueError("Expected a known illustration and example")
        for key, width in (("headline", 18), ("detail", 32)):
            if not isinstance(scene[key], str) or scene[key].count("\n") > 1:
                raise ValueError("Expected one or two lines of public copy")
            for line in scene[key].split("\n"):
                _public_text({key: line}, key, width)


def validate(recipe: dict) -> None:
    """Check the public recipe. The cited commit and its scope require human review."""
    if not isinstance(recipe, dict):
        raise ValueError("Expected a release visual recipe")
    sha = recipe.get("evidence")
    if not isinstance(sha, str) or not re.fullmatch(r"[a-f0-9]{40}", sha) or sha == "0" * 40:
        raise ValueError("Cite a full lowercase public JustRust commit SHA")
    if recipe.get("graphic") == "walkthrough":
        _walkthrough(recipe)
        return
    if recipe.keys() != _FIELDS:
        raise ValueError("Unexpected release measurement fields")
    _public_text(recipe, "title", 36)
    _public_text(recipe, "method", 48, 10)
    if _public_text(recipe, "before", 20) == _public_text(recipe, "after", 20):
        raise ValueError("Use distinct comparison labels")
    runs, statistic = recipe["runs"], recipe["statistic"]
    if (type(runs) is not int or not 1 <= runs <= 999_999
            or statistic not in ("single", "median", "mean", "peak", "p95", "p99")
            or (runs == 1) != (statistic == "single")):
        raise ValueError("Specify a consistent statistic and sample count per side")
    unit, graphic = _unit(recipe["unit"]), recipe["graphic"]
    if graphic not in ("race", "bars"):
        raise ValueError("Expected a race or bars graphic")
    if unit in COSTS and graphic != "bars":
        raise ValueError("Use bars, not a race, for resource consumption")

    rows = recipe["metrics"]
    if not isinstance(rows, list) or not 1 <= len(rows) <= 3:
        raise ValueError("Expected one to three measurements")
    labels, numbers = set(), []
    for row in rows:
        if not isinstance(row, dict) or row.keys() != {"label", "before", "after"}:
            raise ValueError("Expected a metric label and two raw values")
        label = _public_text(row, "label", 18)
        if label in labels:
            raise ValueError("Duplicate metric label")
        labels.add(label)
        numbers.extend(_measurement(row[key]) for key in ("before", "after"))
    if max(numbers) > 1000 * min(numbers):
        raise ValueError("Measurements must fit one legible linear scale")


def _unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("Duplicate JSON field")
    return obj


def _json_float(token):
    # Reject excess precision before a float conversion could round it away.
    if Decimal(token).as_tuple().exponent < -6:
        raise ValueError("Use at most six decimal places")
    return float(token)


def load_recipe(tag: str) -> dict | None:
    """Only an absent recipe is optional. Never follow a link out of the checkout."""
    if not isinstance(tag, str) or len(tag) > 250 or not STABLE_TAG.fullmatch(tag):
        raise ValueError("Expected a canonical stable tag such as v0.1.133")
    path = ROOT / "changelog" / "visuals" / f"{tag}.json"
    try:
        for directory in (path.parent.parent, path.parent):
            if not stat.S_ISDIR(directory.lstat().st_mode):
                raise ValueError("Expected real directories for release measurements")
        info = path.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(info.st_mode) or info.st_size > 8192:
        raise ValueError("Expected a small regular release measurement file")
    try:
        recipe = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_object,
                            parse_float=_json_float)
    except (InvalidOperation, RecursionError) as exc:
        raise ValueError("Invalid release measurement JSON") from exc
    validate(recipe)
    return recipe


def sample(recipe: dict) -> str:
    runs = recipe['runs']
    return '1 run per side' if runs == 1 else f"{recipe['statistic']} of {runs} runs per side"


def value(number, unit: str) -> str:
    return f"{_measurement(number).normalize():f} {_unit(unit)}"


def multiple(row: dict, unit: str) -> str:
    """Describe direction for time, but always express consumption and rates vs baseline."""
    _unit(unit)
    old, new = (_measurement(row[key]) for key in ("before", "after"))
    if old == new:
        return "1×, unchanged"
    if unit in TIMES:
        ratio = max(old, new) / min(old, new)
        suffix = "faster" if new < old else "slower"
    else:
        ratio = new / old
        suffix = "throughput" if unit in RATES else "baseline"
    # Two decimal places above one, three significant digits below one.
    step = Decimal(1).scaleb(min(0, ratio.adjusted()) - 2)
    result = ratio.quantize(step, rounding=ROUND_HALF_UP)
    return "≈1×" if result == 1 else f"{result.normalize():f}× {suffix}"
