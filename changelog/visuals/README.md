# JustRust release visuals

**No benchmark? No recipe needed.** The announcement workflow turns up to three
shipped changes into a **What changed** poster and a ten-second silent clip.
Each point gets its own illustrated scene. Write short, complete
bullets under `## Highlights` in the release notes, most important first. With
only a generated changelog link, the notifier finds client changes in that tag's
comparison, not unrelated compiler experiments. The card skips unsafe or long
copy rather than cutting a sentence in half. It never infers timings from prose.

To demonstrate a feature or compare measurements, commit a reviewed
`changelog/visuals/vX.Y.Z.json` to `stable` before tagging. Generated files
belong in a fresh review directory, **not** in Git.

- For a feature, see [macOS diagnostics](v0.1.131.json) and
  [building Jcode on Linux for Apple Silicon](v0.1.132.json). A `walkthrough`
  has a title, a public `evidence` commit in the tag, accessible `alt` copy,
  a complementary `poster` and three `scenes`. Each uses an illustration,
  a headline, a detail and a [built-in example](../../scripts/release_metrics.py).
  These are original illustrations, not build captures. No terminal input,
  user logs, paths, recordings or arbitrary commands come from the release.
- For measurements, start from [the Mac edit example](v0.1.133.json). Neither
  a walkthrough's animation speed nor its duration represents a benchmark.

## Preview before shipping

Run from the repository root with Python 3.11+, Pillow 9.2+ and, for clips,
FFmpeg with libx264. On Ubuntu with `python3-pil` and `ffmpeg` installed, use
`/usr/bin/python3`. The following previews run offline without credentials:

```sh
review=$(mktemp -d)
python3 scripts/release_visuals.py --tag v0.1.133 --output "$review/race"
python3 scripts/release_visuals.py --tag v0.1.133 --output "$review/race" --check
python3 scripts/release_visuals.py --tag v0.1.132 --output "$review/walkthrough"

printf '%s\n' '## Highlights' '- Match the Darwin C and C++ CPU baseline to Apple Silicon' > "$review/notes.md"
python3 scripts/release_visuals.py --tag v0.1.130 --highlights "$review/notes.md" --output "$review/card"
```

Inspect `justrust-update.png` at full size and phone width. Check that `release.md`
describes exactly what is pictured. Watch `justrust-update.mp4` and check each
scene at phone width. For `race`, marks bounce between two walls without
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

Discord receives a native clip **and** a poster embedded in one message, with
accessible attachment descriptions, when the same run's files match GitHub.
`bars` uses just the poster. Up to nine additional reviewed gallery cards fit
after the poster. Without local files the notifier can link to the
published assets. Text edits leave media alone. If delivery is uncertain,
inspect the channel and the release receipt before retrying. Use the existing
message ID to edit a delivered post instead of sending another one.

### Add media to an existing announcement

Use the separate [Discord media review workflow](../../.github/workflows/discord-media-refresh.yml)
on `stable`, **not** a rerun of the announcement workflow. It only handles the
reviewed text-only v0.1.131 and v0.1.132 posts and the original v0.1.133 race.
It does not publish assets to GitHub releases, edit their notes or send new messages.

1. Dispatch **preview** for one tag. Inspect the MP4, PNG and `review.json` from
   that run's artifact. Check the existing text, channel, message, cited change
   and which files will be uploaded or retained. The preview has no webhook.
2. Dispatch **apply** on the same `stable` commit with the SHA-256 of that exact
   `review.json` (not the zip). The workflow rebuilds the preview from trusted
   sources. It never executes or publishes files uploaded by an operator.

```sh
tag=v0.1.132
gh workflow run discord-media-refresh.yml --ref stable -f tag="$tag" -f mode=preview
# After the preview succeeds, use its run ID and review all three files.
gh run download "$PREVIEW_RUN" -n "justrust-discord-$tag" -D "$review/$tag"
sha256sum "$review/$tag"/review.json "$review/$tag"/justrust-update.*
# Only after approval, enter the reviewed manifest digest as REVIEW_SHA256.
gh workflow run discord-media-refresh.yml --ref stable -f tag="$tag" -f mode=apply \
  -f review_sha256="$REVIEW_SHA256"
```

The historical race uses the published **five-second** video and PNG, verified
against GitHub's digests. Only the PNG is uploaded. Discord retains the video
by attachment ID. For every edit the webhook must own the recorded message in
Jcode `#release-notes` and its complete text must still match. The editor never
sends content or enables mentions. A fresh read checks the result, including
the embedded PNG bytes. An already complete message is a no-op. On an
ambiguous error inspect the original post, then use **verify** for GET-only
readback. It cannot add missing files. Do not retry an uncertain write or use
the normal notifier to backfill.

```sh
gh workflow run discord-media-refresh.yml --ref stable -f tag="$tag" -f mode=verify
```

## Artwork

The header is a grayscale crop of Jcode's `public/posters/gear.png`. The racers
use [JustRust's front-facing mark](../../assets/justrust-icon.png). The bundled
JetBrains Mono regular and bold fonts are TrueType exports of Jcode's web fonts,
copyright 2020 The JetBrains Mono Project Authors, distributed under the
[SIL Open Font License 1.1](../../assets/release-visuals/OFL.txt). No network
assets or system font lookup are required to draw the artwork.
