# JustRust release visuals

**No benchmark? No recipe needed.** The announcement workflow turns up to three
shipped changes into an illustrated **What changed** card. Write short, complete
bullets under `## Highlights` in the release notes, most important first. With
only a generated changelog link, the notifier finds client changes in that tag's
comparison, not unrelated compiler experiments. The card skips unsafe or long
copy rather than cutting a sentence in half. It never infers timings from prose.

For measured work, commit `changelog/visuals/vX.Y.Z.json` to `stable` before
tagging. Start from [the Mac edit example](v0.1.133.json), not a past chart's
image. Generated files belong in a fresh review directory, **not** in Git.

## Preview before shipping

Run from the repository root with Python 3.11+, Pillow 9.2+ and, for races,
FFmpeg with libx264. On Ubuntu with `python3-pil` and `ffmpeg` installed, use
`/usr/bin/python3`. The following previews run offline without credentials:

```sh
review=$(mktemp -d)
python3 scripts/release_visuals.py --tag v0.1.133 --output "$review/race"
python3 scripts/release_visuals.py --tag v0.1.133 --output "$review/race" --check

printf '%s\n' '## Highlights' '- Match the Darwin C and C++ CPU baseline to Apple Silicon' > "$review/notes.md"
python3 scripts/release_visuals.py --tag v0.1.132 --highlights "$review/notes.md" --output "$review/card"
```

Inspect `justrust-update.png` at full size and phone width. Check that `release.md`
describes exactly what is pictured. For `race`, watch `justrust-update.mp4`:
in the ten-second, silent 720p clip, marks bounce between two walls without
stopping. One round trip is one run (or an inverse rate), and every lane shares
one time scale, so faster lanes complete more trips. It is not screen footage.
`--check` re-renders and compares the complete directory byte for byte. Use
the same fonts, Pillow and encoder environment for reproduction.

To preview an **already public** release from GitHub, set `GH_TOKEN` with read
access. Neither command below writes to GitHub or Discord:

```sh
python3 scripts/publish_release_visuals.py --tag v0.1.132 --output "$review/public"
python3 scripts/post_discord_release.py --repository 1jehuang/justrust --tag v0.1.132 --preview
```

## What qualifies as evidence?

- Cite a full lowercase `evidence` commit SHA in this public repository. Record
  the source, workload, comparable inputs, machine, toolchain, cache state,
  execution mode, runs and result in that commit or its files. The publisher
  checks ancestry against the tag. Reviewers must check the numbers and scope.
- Give a `title`, short `method`, distinct `before` and `after` labels and one
  `unit`. Each of the one to three `metrics` has a unique `label` and positive
  numeric `before` and `after` values. Supply measured values, not multipliers.
  Keep ties and regressions. Use one linear scale and comparable workloads.
- `runs` counts samples **per side**. Use `statistic: single` for one run or
  `median`, `mean`, `peak`, `p95` or `p99` for repeated runs. `graphic: bars`
  makes a poster. `race` adds a clip for times or throughput only. Resource
  costs use bars. See [the validator](../../scripts/release_metrics.py) for
  accepted units and copy limits.

The [Mac measurements](https://github.com/1jehuang/justrust/commit/e608507e757457c7980f223b6ab5a4d9e9ad9130)
are medians of five alternating pairs on local Apple Silicon with rustup and
AC power. They compare foreground wait after edits with opt-in cache warming
off versus on, **not** two releases or overall compilation speed.

## Delivery and recovery

The [announcement workflow](../../.github/workflows/discord-release.yml) checks
out the trusted default branch on first publication or successful completion of
the tag-driven Release workflow. Visual checks and publication are time-limited
and optional. A bad recipe, absent usable copy or renderer failure leaves the
ordinary notification path available. Reruns and manual edits do not generate
new artwork. No installer, platform checksum or build depends on these files.

Only the publisher's explicit `--publish` mode writes release media. It checks
the public stable tag and mutable release, uploads only missing files without
replacement, verifies GitHub's SHA-256 digests and appends one marked Markdown
block after rechecking the notes. Existing visual or Discord markers stop new
publication. Investigate conflicting assets instead of deleting or replacing them.

Discord receives one native clip or still with an accessible description when
the same run's files match GitHub. Without local files it can link to the
published assets. Text edits leave media alone. If delivery is uncertain,
inspect the channel and the release receipt before retrying. Use the existing
message ID to edit a delivered post instead of sending another one.

## Artwork

The header is a grayscale crop of Jcode's `public/posters/gear.png`. The racers
use [JustRust's front-facing mark](../../assets/justrust-icon.png). The bundled
JetBrains Mono regular and bold fonts are TrueType exports of Jcode's web fonts,
copyright 2020 The JetBrains Mono Project Authors, distributed under the
[SIL Open Font License 1.1](../../assets/release-visuals/OFL.txt). No network
assets or system font lookup are required to draw the artwork.
