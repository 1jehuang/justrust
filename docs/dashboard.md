# Justrust Personal Dashboard

The normal justrust install includes the **Justrust Personal Dashboard**, a
read-only terminal dashboard in the same binary:

```sh
justrust interactive dashboard
```

The separate **Justrust Admin Dashboard** (`jr-ops` / `jr-ops-tui`) is for
service operators.

Only the `interactive` namespace enters a terminal UI. There is no automatic
TUI detection, and redirected stdin or stdout is rejected immediately. Existing
build, status, runs, and show commands retain their agent-friendly behavior.
For automation use `justrust status --json`, `justrust runs --json`, and
`justrust show ID --json` instead.

The **Hosted compile reuse** card compares the filtered hosted runs with the selected run. It reports how many listed runs have compiler ledgers, counts reused codegen units and loaded queries, and separates recomputation time by outcome. Missing measurements are not zero reuse. The codegen fraction is a count of units, not a percentage of theoretically avoidable build time.

The dashboard shows active builds observed by this client, recent local runs,
account-private uploaded recordings, and your signed-in account's build allowance.
It uses the same credentials as `justrust login`, without operator access or a
separate installation. Local history works while signed out or offline. Hosted
refresh failures keep the last successful data visible with its age and error.

The Runs card reports two independent percentages. **FRESH** is the share of observed Cargo units that Cargo skipped as up to date: fresh / (fresh + compiled). **CGU** is the share of measured codegen units reused by the compiler. A `check` or `clippy` run can skip most Cargo units without reporting any codegen units. A dash means there is no percentage to calculate, not 0%. Neither percentage measures wall time saved.

The Runs card shows the toolchain and client recorded for each operation. Each is colored against its own service-selected release: green matches, amber is one or two patch or prerelease numbers behind, and red is further behind. Ahead or incomparable versions stay neutral. A dash means the value was not recorded, not that the run used the current version.

## Controls and filters

Use **↑/↓** to select a run, **Enter** for details, **l** for the last 2,000 local
log lines (up to 1 MiB), **a** for full account status and refresh errors,
**r** to refresh, and **q** to quit. **Esc** returns from details, with
**Page Up/Down** for scrolling.

Press **s** for the filter menu: **↑/↓** picks a filter, **←/→** changes it, and
**s** or **Esc** closes it. Filters combine, and the Runs card's top border
always states which are on, with the changed ones highlighted.

| Filter | Choices |
|---|---|
| Project | all projects, or any project with recorded runs (most runs first) |
| Command | check, test, build, release (a release-profile build), clippy, run, other. The kind bar shows how many runs each choice would list. |
| Where | anywhere, hosted only, remote only, local only |
| Result | all, failed, passed, failed on your code, failed on the toolchain or infrastructure |
| Search | command, project path and run ID (Enter keeps it, Esc cancels) |

Shortcuts outside the menu: **c** / **Tab** steps the command kind (back with
**C** / **Shift+Tab**), **w** steps where, **f** toggles failures, **h** toggles
the project you launched from, **/** searches, and **x** or **Esc** clears all.

## Reading the run list

**Hosted** means the build ran on Justrust's managed service. **Remote** means
it ran on a user-managed machine other than the client machine, such as a
self-hosted SSH server. **Local** means it ran on the client machine. These
locations retain their meaning after a build finishes and are independent of
whether its recording is stored locally or in your account.

The Runs card says what happened instead of a bare exit code: `compile error`,
`tests failed`, `your code failed`, `toolchain fault`, `infra fault`,
`interrupted` or `unknown cause`. The cause is the class the recorder stored. A
failure with no recorded class shows its exit code. **OPT** shows the rustc
optimization level observed in recorded units (`0`–`3`, `s`, or `z`). `mixed`
means those units used different levels. `-` means no level was recorded, not
that optimization was disabled. The wide layout ends with the run's age.
Enter shows the run ID and full details.

## Timeline and profiles

**Selected run** shows a chronological elapsed-time bar for the highlighted build.
Read it from 0s on the left. Each cell samples one instant: solid colors show
one category, two-color tiles show concurrent categories, and dots mean no
activity was traced at that instant (not necessarily idle). The numbers at the
ends are elapsed time, not summed task durations. A separate `Cargo elapsed`
bar uses the recorder's clock when it cannot be aligned with the client's.
Runs with only totals say `timeline unavailable` rather than guessing an order.

**Overall profile** adds up the wait of the listed runs and shows each part
as a gauge with its share and total: compiling, running tests, source sync,
artifacts back, hosted overhead, cargo startup, build directory lock, the
justrust client, and other. Timings come from run summaries on this machine:
account-only records are counted on the card's border as runs without timings.

**Compile profile** splits the compiler's own time for the same runs by what
was compiled: workspace crates, test targets, dependencies, proc macros, build
scripts, and cache restores. It sums unit times, and units run in parallel, so
its total is compiler time and exceeds the compiling share of the wait.

Both profiles follow the filters, so choosing a project or a command kind
shows that slice. They sit side by side at 110 columns or more and stack
otherwise. Terminals shorter than 24 rows hide both, and narrow terminals
shorter than 40 rows show only the overall profile.

## Versions

**Versions** shows what is running on each side: this client (and whether it
is a published release or a source build), the hosted service deployment, and
the compiler the service names for hosted builds with its protocol. The border
says `up to date`, `update available`, `ahead of release`, or `update required`
when the client cannot drive the hosted toolchain. The card also shows the
build machine's rustc and reported component count, with a warning if its
toolchain differs from the service default. It sits beside the account card
at 110 columns or more, below it otherwise, and is hidden on narrow terminals
shorter than 30 rows. **v** opens the scrollable full inventory: service build
tag, provisioning bundle hash, toolchain distribution status, and every component
the configured build machine reports (including future component names, rustc,
LLVM, Cargo, jr-cargo, linkers, C compilers, agent, OS and kernel). This is your
configured machine, not the administrator's fleet inventory. Missing versions
are marked as unreported, not guessed. Versions refresh every minute and on
**r** from the main dashboard.

## Run details and history

**Selected run** sits directly above Runs and follows the highlighted row as
you move with **↑/↓**. It shows the result, wall time, location, command,
project and recorded timing breakdown with seconds and percentages. Missing
timings are explicitly marked. Terminals shorter than 24 rows hide this card
to preserve the run list. **Enter** still opens full details.

Builds in progress lead the Runs card as `building` rows with where they run,
the time so far, the estimate and the crates compiling. Rows alternate
background shades. Wall time is colored by length: green under 10 seconds,
plain under a minute, amber under five minutes, red beyond.

The cards follow Jcode's card style: a title and status on the top border,
label and value rows, and `▰▱` gauges.

Account records that carry no command are counted as `other`, never guessed.
Local history is a bounded recent window (up to 200 index entries); the account
list contains up to 50 uploaded runs. Older account records may show unknown
results until opened. Hosted uploads contain summaries, not full output logs.
The dashboard is read-only: it does not start/cancel builds, change routing,
subscribe, spend credits, or modify your account.

## Known work avoided

`justrust savings` totals recorded cache hits across retained run history.
Use `--days 7` for the last week, `--here` for this directory and its children,
or `--json` for structured totals. New run summaries also include the accounting.

The metric is **estimated task time avoided**: the original elapsed durations
of skipped compiler and build-script jobs minus measured cache-hit overhead.
Dependency hits include local, remote, peer, and prebuilt cache tiers without
double counting. Workspace cache hits and build-script hits are counted separately.
Negative savings are retained when restoring costs more than the original job.

This is not CPU time, user wait saved, or a stock-toolchain comparison. Concurrent
jobs are summed, original durations can come from different machines, and misses,
uploads, process startup, recorder work, and other build overhead are not deducted.
Older recordings lack full key-computation overhead and are marked incomplete.
Missing recordings are reported, not treated as zero. Totals cover retained
history on this client, not lifetime or fleet-wide savings. No extra compilation
or baseline replay is performed by this command.
