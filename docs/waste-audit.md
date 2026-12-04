# Static waste and architecture audit (2026-12-03)

Read-only audit. No new builds were run. Source: every
`~/.justrust/runs/*/summary.json` with `start` in the last 60 days
(2026-10-04 .. 2026-12-03), 63,412 runs, 440.8 h of recorded wall time.
Runs from isolated bench homes and from hosted machines' own indexes are not
included, so hosted numbers are the client-visible view.

Hours below are summed run wall time unless marked "wait". See
"True agent wait" for de-overlapped numbers.

## True agent wait (de-overlapped)

Runs were grouped by `meta.json.agent_session` (2,626 agent sessions,
plus cwd for runs without one) and their `[start, start+wall]` intervals
unioned per session, so concurrent builds from one agent count once.

| Measure | Hours |
|---|---:|
| Sum of run wall | 440.5 |
| **Agent wait** (sum over sessions of per-session union) | **403.9** |
| Agent sessions only | 360.6 |
| Machine-busy (global union, any build running) | 232.4 |

Agents rarely overlap their own builds (8% reduction), so the 440 h sum is a
fair proxy for agent wait. The global union (232 h) is wall-clock time with
at least one build in flight, i.e. many parallel swarm agents each waiting.

De-overlapped per category (agent wait):

| Category | Runs | Sum h | Wait h |
|---|---:|---:|---:|
| failing tests | 5,551 | 134.3 | 123.3 |
| tail > 5 s | 2,183 | 112.5 | 99.5 |
| hosted | 33,005 | 197.1 | 185.8 |
| `JUSTRUST_REMOTE=off` (opt-out) | 6,520 | 103.6 | 93.3 |
| fallback after remote failure | 2,006 | 24.6 | 22.6 |

Correction to the first pass: `place` only exists in newer runs. Using
`remote.machine` as well, hosted is 197 h (33k runs), not 51 h. Hosted
wall by month: Oct 117.8 h (sync 9.9 h), Nov 74.0 h (sync 13.1 h),
Dec 1-3 6.0 h (sync 1.5 h).

## Hosted-side data

The hosted host is not reachable over SSH (native transport only), and
`justrust records list` returns only the latest 50 records (45 from this
laptop, 5 from CI runners), so it adds nothing beyond local summaries. The
host-side view comes from the `e2e.segments` the host returns in every
hosted summary (13k runs with segments): `host.compile` 53.7 h,
`host.lock_wait` 8.3 h, `host.cargo_startup` 6.3 h, `sync.lock_wait` 6.1 h,
`host.tests` 5.6 h, `sync.push` 3.9 h, `remote.artifacts` 3.6 h,
`sync.link` 2.3 h, `remote.admission` 2.3 h. Older hosted runs only have
`sync_ms`: 24.5 h of sync over 60 days, with single syncs up to 320 s in
October. `~/.justrust/remote/daemon.log` shows transport faults: rsync
broken pipes and IO errors (~190), "could not resolve build.jcode.sh" (78),
failed hosted session recovery (37), native auth failures (31), and
"No space left on device" writes (21).

Gap: `justrust records` needs pagination or a server-side aggregate query
so hosted-host build records can be mined directly.

## Where the 440 h went

| Phase (summary `phases`) | Hours | Share |
|---|---:|---:|
| compile | 203.1 | 46% |
| test_run | 116.1 | 26% |
| tail (wall after build end, minus test_run) | 72.6 | 16% |
| lock_wait | 18.8 | 4% |
| startup | 16.0 | 4% |
| build_gaps | 14.2 | 3% |

By subcommand: test 315 h (35k runs), build 64 h, check 37 h, clippy 8 h,
run 15 h. By place: local 242 h (30k runs), hosted 198 h (33k runs). (Correction: the
`place` field only exists on newer clients, so keying on it undercounted hosted
as 51 h. Keying on `remote` gives the numbers above; see the gaps section.)
By cwd: repos 267 h, `~/.jcode/scratch` 141 h, bench 34 h.
Half-month trend: Oct 1-15 54 h, Oct 16-31 259 h, Nov 1-15 87 h,
Nov 16-30 35 h, Dec 1-3 6 h.

## Local routing and fallback (new cause)

`meta.json.route` records why a build ran locally. Unioned agent wait:

| Route reason | Runs | Sum h |
|---|---:|---:|
| `JUSTRUST_REMOTE=off` (explicit opt-out, mostly benches and fixtures) | 6,520 | 103.6 |
| **remote failed in the last N minutes** (fallback) | 2,006 | 24.6 |
| `run` always runs locally | 385 | 12.0 |
| debug/cross `build` runs locally | 1,018 | 4.5 |
| measured: local faster than remote | 129 | 1.5 |
| no history / fresh local sample | 61 | 1.1 |

Fallback is real but bounded: 22.6 h of agent wait ran locally because a
recent remote failure tripped the breaker. Its excess cost is the gap
between local and hosted time for those commands (not measurable
statically, upper bound 22.6 h). The breaker is per-machine and
time-based, so one transient rsync error sends every agent local for
minutes. Fixes: retry the hosted path once before tripping, scope the
breaker to the failing class of error (DNS, auth, disk full) and the
workspace, and probe recovery in the background instead of waiting out
the window. The 103.6 h of `JUSTRUST_REMOTE=off` is policy, not waste, but
it is the largest local-routing bucket and should be audited per caller:
AGENTS.md asks for hosted by default.

## Ranked findings

### 1. Failing and hung test runs: ~134 h (+ most of the 72 h tail)

5,547 runs with failing tests account for 134 h. Runs with `tail > 5 s`
are almost all `test` (1,987 runs, 56.5 h) and `run` (141 runs, 14 h).
120 runs had `tail > 300 s`, up to 2,998 s (scratch `h2`, `jrhead`,
`m1644`, `justrust-clean-room`). Tail is defined in `src/summary.rs:1337`
as `wall - build_end - test_run`, so time spent in test binaries that were
never parsed as libtest results (hangs, timeouts, killed processes, doctests,
non-libtest harnesses) lands in "tail" with no attribution.

Fixes:
- Per-test wall-clock watchdog by default: report the hung test name after
  N x its historical duration and kill it, instead of waiting for the agent
  harness timeout. The test pool (`src/test_pool.rs`) already owns execution.
- Fail fast across binaries: once a failure is seen and the agent asked for a
  filter, stop scheduling further binaries unless `--no-fail-fast`.
- Attribute tail: record per-binary start/end even without libtest JSON so
  `tail` shrinks to true client overhead. Add a `waste` line for unparsed
  test time.
- Run previously failing tests first (failure-ordered scheduling); the agent
  sees the answer in the first seconds.

### 2. Pure rebuild cascades from upstream changes: largest unit count

Rebuild reasons, unit-weighted (count of unit rebuilds):

| Reason | Units |
|---|---:|
| dependency X was rebuilt | 152,869 |
| the toolchain changed | 115,829 |
| the config settings changed | 47,161 |
| the file X has changed | 34,163 |
| info of dependency X changed | 7,114 |
| path to the source changed | 5,671 |
| couldn't read metadata for file X | 2,603 |
| env CLIPPY_ARGS changed | 1,839 |
| env JCODE_BUILD_GIT_HASH changed | 315 |

Only 34k of ~370k unit rebuilds are caused by an edited file. The rest is
propagation or environment churn.

Fixes:
- **Early cutoff on rmeta/interface hash** (jr-cargo): "dependency was
  rebuilt" should not dirty dependents when the dependency's public metadata
  hash is unchanged. This is the single biggest architectural lever; it
  turns body-only edits from O(dependents) to O(1).
- **Toolchain churn (490 runs, 4.8 h compile, 115k units)**: every
  `ship-toolchain` promotion invalidates every target dir on every machine.
  Pre-warm: after promotion, rebuild dependency graphs of recently active
  workspaces on hosted and seed depcache/prebuilt keys before agents hit
  them. Separate the cache key for std/proc-macro ABI from cosmetic version
  bumps so a client-only metadata bump does not force rebuilds.
- **Config churn (497 runs, 6.1 h compile)**: `check`/`clippy`/`test`
  alternation and RUSTFLAGS differences between paths flip fingerprints.
  Normalize the flags justrust injects so all subcommands share a profile,
  and keep per-config artifact slots instead of overwriting one.
- **CLIPPY_ARGS (1,839)** and `JCODE_BUILD_GIT_HASH`/`SEMVER`: env inputs
  that dirty whole crates. Track clippy lint args outside the rustc
  fingerprint (lints do not change codegen), and suggest the project gate
  git-hash env behind a separate small crate.
- **"path to the source changed" (5,671) and "couldn't read metadata"
  (2,603)**: scratch copies and mirror namespaces move sources. Use
  path-independent (content + relative path) fingerprints so copied
  workspaces reuse artifacts.

### 3. Lock contention: ~33 h

Local `lock_wait` 18.8 h. Hosted e2e adds `host.lock_wait` 8.3 h,
`sync.lock_wait` 6.1 h, `build.lock_wait` 0.9 h. Locks recorded:
"package cache" 4,511 runs, "build directory" 3,526, shared package cache 46.

Fixes:
- Package cache lock is held for resolution even when nothing is
  downloaded. Make offline-resolvable builds take it read-only (jr-cargo).
- Build directory lock: concurrent agents on one checkout serialize whole
  builds. Move to per-unit locking in jr-cargo (units are content-addressed
  already for depcache) so two agents share completed units instead of
  waiting for the whole build.
- Hosted: `sync.lock_wait` means sync of one workspace waits on another
  build of the same mirror. Snapshot the mirror per run (copy-on-write)
  instead of locking.

### 4. Process and startup overhead: ~37 h

`startup` 16 h, `build_gaps` 14.2 h, hosted `host.cargo_startup` 6.3 h.
build_gaps is idle time between units on the critical path: jr-cargo
spawning rustc processes, the shim recording, and dep-info round trips.

Fixes:
- Resident jr-cargo per workspace (buildd already exists) so resolution,
  fingerprint loading and unit graph are kept warm. `host.cargo_startup`
  at 6.3 h over 13k hosted runs is ~1.7 s/run that a resident process removes.
- Resident rustc for local crates (already present for relink): extend to
  check/test frontends to remove per-unit process spawn and std metadata
  loading.

### 5. No-op repeats: ~9.3 h

11,412 runs repeated the same args in the same cwd after a success, had no
file-changed reasons and compiled 0 units (test 5,359, build 3,535, check
1,782). Each still paid startup, fingerprint walking and, for tests, a full
rerun.

Fix: a content-addressed result cache keyed by (source tree hash, args,
toolchain, env). For `check`/`clippy`/`build` replay output instantly; for
`test`, rerun only tests whose binary hash changed (`test-reuse` exists,
should be the default fast path, then report "N cached passes").

### 6. Dependency compiles in agent runs

6,266 runs compiled at least one dependency (not a local crate), 70.9 h
of wall in non-local top units. These should be depcache or prebuilt hits.
Main causes visible above: toolchain changes and config changes (2),
path changes, and feature unification differences between `-p` subsets.

Fix: prebuilt registry keyed by feature set should be populated from the
feature sets actually requested (mine `units.jsonl` for missed keys), and a
`waste` line should name each dependency compile that missed the cache and
why.

### 7. Hosted transfer: ~13 h

`sync.push` 3.9 h, `remote.artifacts` 3.6 h, `sync.link` 2.3 h,
`remote.admission` 2.3 h, `sync.barrier` 1.7 h. Small per run, but paid on
every hosted run. Fix: stream diagnostics before artifacts and skip artifact
download for `check`/`clippy`/`test` unless the agent needs binaries locally.

## Gaps addendum: true wait, hosted, local fallback

Same 60-day window, source `~/.justrust/index.jsonl` + per-run `meta.json`
(`route`) and `summary.json` (`remote.sync_ms`). Still read-only.

### De-overlapped wait

| Slice | Summed wall | Per-session union | Global union (any run active) |
|---|---:|---:|---:|
| all | 440.1 h | 411.0 h | 232.5 h |
| hosted | 198.0 h | 188.7 h | 130.1 h |
| local | 242.1 h | 224.9 h | 130.6 h |
| repos only (no scratch/bench) | 265.8 h | 252.3 h | 168.0 h |

Within one agent session runs rarely overlap (7% overcount), so per-session
union (~411 h) is the right measure of agent wait. The global union (233 h)
is wall-clock time with at least one build running. Concurrency profile of
that 233 h: 1 run 142 h, 2 runs 46 h, 3 runs 19 h, 4+ runs 26 h. So 39% of
build-time has 2+ concurrent builds, which is where lock contention (finding
3) and local CPU contention come from. Rankings by summed hours stand. The
absolute numbers shrink about 7% for agent wait.

### Hosted

Hosted is 45% of wall (198 h, 33k runs), not 12%. Client-measured
`remote.sync_ms` totals 25.0 h over 32.5k hosted runs (avg 2.8 s/run, 13% of
hosted wall). That replaces finding 7's 13 h estimate. Per-run sync is the
largest fixed hosted cost, ahead of startup. Fix: content-addressed
incremental source sync with a persistent watcher-fed manifest (send only
dirty files, no tree walk), sync overlapped with cargo's resolve. Hosted-side
indexes were not readable from here. `justrust records` only lists this
laptop and CI runners, so hosted queue and server-side compile time are not
separately quantified yet (gap remaining).

### Local fallback as its own category (`meta.json` `route`)

| Why local | Runs | Hours |
|---|---:|---:|
| `JUSTRUST_REMOTE=off` with no reason (mostly bench/scratch harnesses) | 5,918 | 98.3 |
| router not consulted (pre-router clients, Oct) | 19,860 | 94.1 |
| **remote failed in the last N minutes (backoff fallback)** | 1,973 | **24.5** |
| `run` always local | 383 | 12.0 |
| debug/cross `build` local | 1,018 | 4.5 |
| router measured local faster | 129 | 1.5 |
| explicit reasons (fixtures, Android, outage, disk full) | ~250 | ~3 |

True involuntary fallback (backoff after a remote failure, confirmed outage,
hosted disk full, lost connection) is ~25 h, ranking it between lock
contention (finding 3) and no-op repeats (finding 5). Every backoff run also
paid the failed remote attempt first. Fixes: shorten the backoff to a health
probe instead of a fixed window; fail over to a second hosted machine before
local; and treat the disk-full outage (2026-10-19 worktrees) with per-tenant
target quotas plus GC on the host. Unreasoned `JUSTRUST_REMOTE=off` (98 h) is
mostly benchmark baselines and is not waste, but it hides fallback. Making
`JUSTRUST_REQUIRE_LOCAL_REASON` the default would make this table exact.

### Updated ranking

1. Failing/hung test runs ~134 h (unchanged)
2. Rebuild cascades (unit count, unchanged)
3. Process/startup overhead ~37 h
4. Lock contention ~33 h (concentrated in the 39% concurrent time)
5. Hosted sync ~25 h (was 13 h)
6. Involuntary local fallback ~25 h (new)
7. No-op repeats ~9 h

## Cascade cutoff potential (interface-hash early cutoff)

Read-only. Each "the dependency `X` was rebuilt" reason was followed
through the same run's `rebuild_reasons` to the unit that started the chain.
Hours are the summed `top_units` wall of the cascaded units, so they are a
lower bound (only top units carry timings).

| Chain root | Cascaded units | Share | Top-unit hours |
|---|---:|---:|---:|
| config/profile change | 74,884 | 51% | 4.7 |
| source file edit (`src/*.rs` 23.2k, non-.rs inputs 0.9k) | 24,169 | 16% | 19.5 |
| root not reported in the run (build-script reruns, dedup) | 23,745 | 16% | 8.2 |
| name collision lib/test of same package (unresolvable) | 18,677 | 13% | 2.2 |
| missing artifact / unreadable metadata | 1,509 | 1% | 1.7 |
| toolchain | 1,158 | 1% | 0.1 |
| source path moved, CLIPPY_ARGS, other env | ~2.4k | 2% | 0.4 |

Only file-edit roots are cutoff candidates. When config, toolchain, or path
changes, every dependent's own fingerprint changes too, so interface
hashing cannot skip them. Those need the config/toolchain fixes in finding 2.

How often an edit leaves the public interface unchanged was estimated from
git history since 2026-10-01 (per-file commit diffs, non-test files). A
file counts as interface-touching if any changed line is an item header (`fn`,
`pub`, `struct`, `enum`, `trait`, `impl`, `use`, `mod`, attribute, macro). Body-only
files: justrust 12%, jcode 39%, jcode-desktop 43%. This is a strong lower
bound. Commits bundle many agent iterations, and private `fn`/`use`/`impl` lines
are counted as interface changes although they do not change exported
metadata. In the other direction, rmeta embeds MIR for generic and
`#[inline]` functions, so some body edits do change it. Working range for
agent edit iterations: **30-60% of file-edit cascades have an unchanged
interface**, so **7k-15k of the 147k dependency-driven units (5-10%)**, or
**~6-12 h** of the 19.5 h measured on top units. Cutoff also shortens the
critical path for the edit-check-test loop, because the skipped units sit
directly behind the edited crate.

Conclusion: early cutoff is worthwhile but not the biggest lever on this
data. Half of all cascade units come from config/profile flips. Fixing
those (one shared profile for check/clippy/test, per-config artifact slots)
removes more units than cutoff does. Cutoff ranks second.

### Toolchain rebuilds (115k units) by cause

Each run with "the toolchain changed" was compared against the toolchain id
of the previous run in the same cwd and against the 36
`toolchain/version.toml` bumps in the window.

| Cause | Runs | Units |
|---|---:|---:|
| same toolchain id as the previous run in this dir (another process with a different rustc, e.g. stock vs jr, hosted mirror, or bench harness, built the dir in between) | 327 | 54,977 (48%) |
| switch back to a toolchain this dir used before (flip-flop) | 60 | 30,766 (27%) |
| promotion: first use of a new toolchain within 7 days of a bump | 81 | 24,273 (21%) |
| new toolchain id not near a promotion | 16 | 5,004 (4%) |

Promotions explain only about a fifth. About three quarters come from several
rustc builds sharing one target dir. Fix: key target dirs (or the artifact
slot) by toolchain id, so stock, jr, and old/new promoted toolchains each
keep their own fresh artifacts and no flip ever invalidates another's. This
is cheap in jr-cargo (slot = hash(toolchain id), with LRU GC) and removes
~85k units. Pre-warming after promotion (finding 2) covers the rest.

### Toolchain flip fix (shipped in source, 101b4a15b)

Root cause: on `-nightly`/`-dev` compilers cargo hashed only the channel
into `-C metadata`. jr-rustc and the store nightly (`nightly-2026-10-08`)
both report `1.101.0-nightly`, so they shared artifact names and
fingerprint dirs. 92% of toolchain-changed units were on hosted, where
`hosted_default` sends cross builds and builds without an obtainable jr
prefix to the store nightly in the same mirror target dir. jr-cargo now also
hashes the `commit-hash:` line, so each compiler build keeps its own
artifacts. Cost: one cold rebuild per dir after rollout, and old
toolchains' artifacts stay until target eviction (watch hosted disk). It
takes effect once the next toolchain promotion ships jr-cargo.

### What the 51% config/profile cascades are

All 47k "the config settings changed" units are cargo's fingerprint
`config` field. It hashes the **linker** (`target_linker`), `allow-features`,
`-Zpublic-dependency`, and `-Zembed-metadata`, not profiles or RUSTFLAGS
(those are separate reasons: profile 21, rustflags 20, features 56). Comparing
each flipped run's `meta.json` with the previous run in the same dir:

| Diff vs previous run | Units |
|---|---:|
| no env difference recorded (hypothesis: runtime linker choice, unverified) | 18.6k |
| `real_cargo` differs (stock cargo vs jr-cargo) | 13.6k |
| `CARGO_TARGET_DIR` differs | 12.4k |
| `real_rustc` differs | 5.4k |

The transitions are mostly same-command: local `test`→`test` 17.6k,
`check`→`test` 6.6k, `build`→`test` 3.2k. So this is not a profile
mismatch between subcommands. Both causes are unifiable in jr-cargo:
- **Linker:** hash the linker only for units that link (bin, test, dylib,
  cdylib, proc-macro, and not `check`). It cannot affect rlib/rmeta bytes, so
  every lib unit stops flipping when the native linker selection changes.
- **Stock vs jr cargo:** the two disagree on `-Zembed-metadata` defaults and
  share filenames for the same reason the compilers did. Add a cargo-identity
  line to the jr-cargo metadata hash, or never run stock cargo on a dir jr-cargo
  owns, so each keeps its own artifacts.

### Early cutoff design sketch (jr-cargo + jr-rustc)

1. **Interface hash from jr-rustc.** When writing rmeta, jr-rustc computes
   a stable hash of the exported metadata: public item signatures, exported
   MIR (generic/inline), macros, trait impls, and crate attributes. It
   excludes spans, the local source hash, and private items. It goes next
   to the rmeta as `<crate>.ifh` and is reported to Cargo through the JSON
   artifact notification.
2. **Fingerprint by dependency interface, not by mtime/rebuild.** In jr-cargo's
   `Fingerprint`, replace the dependency fingerprint input (today the dep's
   own fingerprint hash, so any rebuild propagates) with the dep's `.ifh`
   for rlib/rmeta deps. proc-macro and build-script deps keep full hashing,
   because their behavior can change without an interface change.
3. **Dynamic cutoff in the scheduler.** Unit A is rebuilt, emits rmeta early
   (pipelining). Compare its new `.ifh` with the stored one. If unchanged,
   mark dependents waiting on A fresh again and drop them from the queue,
   unless their own inputs changed. This needs a "maybe dirty" state in
   `JobQueue` that resolves when the dependency's rmeta notification arrives.
4. **Linking still happens.** Binaries and test executables that
   transitively link A must relink (codegen changed), but they do not need to
   recompile. Only the final link and the test-binary units rerun.
5. **Correctness.** Version the `.ifh` scheme in the toolchain cache key.
   Fall back to full propagation when `.ifh` is missing (stock rustc). Add a
   check mode (`JUSTRUST_CUTOFF_VERIFY`) that rebuilds anyway and asserts
   identical rmeta for dependents, run in CI against the synth workload
   before making cutoff the default.
6. **Measure.** `bench/suite.py` synth before/after. Expected win is
   concentrated on edits to lower crates in multi-crate workspaces
   (jcode-desktop, jcode).

## Static pipeline model

```mermaid
flowchart LR
  A[agent cmd] --> B[client: route, roots, early]
  B -->|local| C[shim + jr-cargo resolve, fingerprint]
  B -->|hosted| H[sync push/link/barrier] --> HC[host cargo_startup] --> C2[jr-cargo on host]
  C --> L[locks: pkg cache, build dir]
  L --> U[unit graph: deps via depcache/prebuilt, local via rustc]
  U --> R[jr-rustc per unit: frontend, codegen, link]
  R --> T[test pool: run binaries]
  T --> S[record + summary]
  C2 --> U
```

Critical path for a typical agent edit-test: startup, lock, fingerprint walk,
recompile of the edited crate, **cascade of dependents** (finding 2),
link, test run, tail. Duplicated work across components:

- Fingerprinting is done by jr-cargo, then partly again by the client
  (`early.rs`, `test_pool`, `test-reuse`) to decide whether to skip. One
  content-addressed unit hash owned by jr-cargo should serve all three.
- Cache lookup exists in three places: `depcache.rs` (client), prebuilt proxy,
  and hosted artifact cache. Unify behind one jr-cargo cache interface.
- Recording runs as a process-sampling shim beside cargo; phase data already
  comes from jr-rustc. Moving unit timing into jr-cargo removes sampling
  gaps (part of `build_gaps`).
- Hosted path runs a second jr-cargo startup after the client has already
  resolved roots locally.

## Proposed priority (revised with agent wait)

| # | Fix | Agent wait addressed |
|---|---|---:|
| 1 | Test watchdog, fail-fast, tail attribution | ~123 h failing tests, ~100 h tail (overlapping) |
| 2 | Rmeta-hash early cutoff, toolchain pre-warm, config normalization | most of 203 h compile (unit-count driven) |
| 3 | Lock fixes (per-unit build lock, read-only package lock, CoW mirrors) | ~33 h |
| 4 | Resident jr-cargo, local and hosted | ~37 h |
| 5 | Smarter remote-failure breaker and transport hardening | up to 22.6 h fallback + 24.5 h sync |
| 6 | Result cache for no-op repeats | ~9 h |
| 7 | Audit `JUSTRUST_REMOTE=off` callers | 93 h routed local by policy |

Each must be measured before and after per AGENTS.md; numbers here are only
the ranking basis.

## Cascade roots by edited crate (addendum)

Data: 65,200 local run summaries (`~/.justrust/runs/*/summary.json` plus
`units.jsonl`), mined with a script that attributes each rebuilt workspace
unit to the edited unit whose change started it (following cargo's
`info of dependency X changed` / `the dependency X was rebuilt` chain back
to a `the file ... has changed`, feature or source-path root). Cache hits
and failed compiles are excluded. Runs whose reasons include
`the toolchain changed` (490 with local compiles, 20,359 reason lines) are
a separate category: no cutoff helps there, the fix is toolchain churn
(see above).

| quantity | value |
|---|---|
| runs with an edit root and local compiles | 23,883 |
| of which rebuilt at least one dependent unit | 5,530 (23%) |
| wall in root (edited) units | 21.2 h |
| wall in dependent units (cutoff upper bound, CPU-ish) | 41.3 h |
| wait after the last root unit finished (upper bound on wait saved) | 32.1 h |

Dependents per cascading run: 1 unit in 1,356 runs, 2 to 9 in 2,333, 10+
in 1,841. The roots that drive it are the hub crates of jcode:

| root | dependent wall | dependent units |
|---|---|---|
| jcode-base | 7.1 h | 6,477 |
| jcode-build-meta | 4.2 h | 3,405 |
| jcode-app-core | 3.5 h | 1,133 |
| jcode-core | 2.8 h | 4,847 |
| jcode-tui | 2.1 h | 883 |
| jcode-provider-core | 1.7 h | 2,723 |
| jcode-message-types | 1.7 h | 3,542 |

These are upper bounds: they assume every edit left the root's public
metadata unchanged. Body-only edits (the common agent edit) do; signature
edits do not. Wall sums overlap across parallel units, so the 32 h tail
is the better wait estimate, and it is per run, not de-overlapped across
concurrent agents (see "True agent wait"). `jcode-build-meta` stands out:
it is a build-metadata crate whose content changes on every build, so a
cutoff there is near certain and its 4.2 h is close to fully recoverable,
even before compiler work (it can also be fixed by not embedding volatile
data in a hub crate).

## Correction: early cutoff already exists (2026-12-03)

Interface-hash early cutoff is not a proposal. It is built and live:
jr-rustc writes `<rmeta>.jriface` (the shim sets `JUSTRUST_RUSTC_IFACE_HASH=1`
on jr toolchains), and jr-cargo `fingerprint/jr_cutoff.rs` swaps a dirty job
for a fresh one when every rmeta dependency's interface hash matches the
recorded one (`JUSTRUST_CARGO_CUTOFF`, default on). Current hosted slots
contain `.jriface` sidecars, so the default toolchain ships it.

Why "dependency X was rebuilt" cascades still dominate the records:

- **The counts overstate real rebuilds.** The dirty reason is decided at
  plan time; the cutoff probe runs later, after the dependency finishes,
  and replaces the job. Recorded reasons therefore include units that were
  then skipped. Skips go only to `JUSTRUST_CARGO_CUTOFF_LOG`, which runs do
  not set, so the records cannot tell cut-off units from rebuilt ones. The
  153k figure is an upper bound on cascade work, not a measurement.
- **Eligibility is narrow.** Only `check` libs and non-linking `build` libs
  qualify. Test-mode units (every dependent crate's `--lib`/`--tests`
  target in `justrust test`), binaries, proc macros and build scripts are
  never cut off, and test runs are the bulk of agent time.
- **Most cascade roots change the interface by construction.** Toolchain
  and config roots (the largest groups) change every hash, so cutoff
  cannot help them.

Recording fix (this commit): each compiled unit now carries `iface_hash`
in `units.jsonl` (read from the sidecar after a successful compile, never a
cache key input). Consecutive equal hashes for the same unit across runs
show cutoff potential directly. Next steps: record cutoff skips in the run
summary (have jr-cargo emit a skip line the client parses, so dirty reasons
are corrected), and extend eligibility to test-mode units whose only dirty
inputs are rmeta dependencies with unchanged interfaces (relink only, or
reuse when no codegen input changed).
