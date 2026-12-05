# Benchmarks

**Canonical result: [`bench/SCOREBOARD.md`](SCOREBOARD.md).** It is the one
place to look for "how fast is justrust right now". `bench/holistic.py`
(stock local Cargo vs hosted justrust over telemetry-weighted workflows)
regenerates it after every complete, valid run, and appends every run
(including partial and invalid ones) to `bench/scoreboard-history.csv`.
Commit both after a run. Raw JSON stays in the gitignored `bench/results/`
and the record store. Run on AC power with epp=performance or samples are
rejected.

Every scenario is an independent job (`holistic.py run <scenario>`), stored
on its own in `bench/results/holistic/`; `holistic.py table` assembles the
latest valid results. Stock timings do not depend on justrust, so stock is
measured once per machine, stock cargo version and repo pins (on AC), and
reused. Hosted scenarios run concurrently and do not need AC. Refresh one
row by rerunning only that scenario.

Each run also freezes its stack at startup: it copies the current
`justrust` binary and pins the service's active hosted compiler
(`JUSTRUST_TOOLCHAIN=jr-...`). Client releases and toolchain promotions
during a run no longer change what is measured, and any hosted sample built
with a different compiler is rejected.

Three layers, from "what agents actually wait for" to "why":

| | tool | question | output |
|---|---|---|---|
| System 1 | `bench/trend.py update` | Are real agent builds in Jcode, Desktop, justrust getting faster than before justrust? | `bench/trend/TREND.md`, `daily.csv`, `reuse.csv` |
| System 2 | `bench/factors.py run` | What is each factor (depcache, slots, linker, ...) worth on its own? | `bench/FACTORS.md`, `bench/results/factors-*.json` |
| System 3 | `bench/versus.py run` | How much faster is justrust than the stock toolchain, with and without its caches? | `bench/VERSUS.md`, `bench/results/versus-*.json` |
| Suite | `bench/suite.py run` | Did this commit make the standard scenarios faster or slower? | `bench/results/*.json`, `compare` |

System 3 and the suite also run the **synthetic agent workload**
(`--synth SEED`, see `bench/synth/README.md`): points sampled from how
agents really call cargo (mined from Jcode sessions: command, what was
edited before it, where), turned into concrete edits on the pinned
snapshots. Its headline is the expected wait per agent call. Prefer it for
any claim about agents in general; the named scenarios stay for targeted
questions and for comparing with older results.

## Direct justrust versus Cargo versus Blaze

`bench/three_stack.py` is the controlled-local common-subset comparison. It
compares the installed shipping client, explicit stock Cargo/rustc, and a
source-built Blaze executable, rather than relabeling experimental native
feature toggles as stack comparisons. See
[`docs/three-stack-benchmarks.md`](../docs/three-stack-benchmarks.md) for the
identity, cache, correctness, repetition and coverage contract. These focused
results do not replace the comprehensive synthetic gate below.

## Same-compiler reuse attribution

Do not use the Blaze-derived resident engine as evidence of retaining the
shipping rustc compiler's state. For an offline comparison of two recorded
shipping `summary.json` files, use:

```sh
python3 bench/stable_reuse_attribution.py BEFORE/summary.json AFTER/summary.json \
  --baseline-toolchain jr-EXACT_ID --candidate-toolchain jr-EXACT_ID \
  --baseline-backend llvm --candidate-backend llvm
```

The identities are explicit caller attestations checked against recorded
provenance where available. Keep the executable, driver, sysroot, flags,
workload, execution mode and cache preparation matched independently. A shared
toolchain name alone is not a binary hash verification. The tool rejects known
identity conflicts, reports missing telemetry as unknown, and keeps nested
client/sync/host observations and parallel compiler-phase sums separate.
Incremental cache I/O is not a measurement of all query-cache work. One pair
is descriptive attribution, not a causal speedup or a comprehensive gate.
A live compiler-state RAM tier must actually exist and pass invalidation and
memory-budget checks before it can be included in a three-tier comparison.

The existing native disk-retention switches can be tested with one frozen LLVM
rustc, independent of the alternate resident engine:

```sh
python3 bench/same_rustc_retention.py \
  --compiler /absolute/frozen/sysroot/bin/rustc \
  --output-parent "$JCODE_SCRATCH_DIR" --repetitions 4 --items 32
```

This is a local-only native incremental-protocol acceptance test. It forces
unchanged recompilations that Cargo would skip, rotates OFF/ON order, and
checks type errors, recovery, runtime output and incremental fingerprints.
Both associated-item and small-query disk-retention flags change together,
so it does not isolate their individual contributions. Schema 2 receipts
hash the executable, driver and installed sysroot/LLVM artifacts before and
after execution, retain raw results privately, and use the normal account
record upload queue. It does not measure a live RAM tier, hosted request
latency, eviction policy or general agent workload performance.

## Find the expensive lock queues first

Read existing run summaries without starting builds or changing caches:

```sh
python3 bench/lock_report.py --since 1d --limit 1000
python3 bench/lock_report.py --since 7d --format json
```

The inventory keeps measured source-sync queueing, estimated Cargo lock waits,
and hosted admission separate. Cargo's legacy stderr-based durations can include
time until the next output line, so they are not exact lock acquisition timings.
Mixed package-cache/build-directory labels cannot allocate that aggregate to
individual locks. Missing telemetry is unknown, not zero. Overlapping views
must not be added together. Benchmark scratch runs are excluded by default.
The output includes sample run IDs for `justrust show` and `justrust log`.

To check the local Linux lock protocol independently of compilation:

```sh
python3 bench/package_cache_contention.py -n 3 --hold-seconds 0.1 \
  --out bench/results/package-cache-protocol.json
```

This uses private temporary files to exercise all download/shared/mutate and
same/different-target lock pairs and uploads the diagnostic through the normal
record store. Download-exclusive and shared cache readers can coexist, whereas
cache mutation must exclude readers. It does not invoke Cargo, measure hosted
builds, or prove a speedup. Do not delete or bypass locks that protect cache
mutation. Use the real target-lock acceptance below and the comprehensive gate
for their respective claims.

## Hosted ext4 target-lock contention acceptance

The ordinary suite forces a target directory, which intentionally disables
agent build slots. `bench/contention.py` instead measures a tiny content-pinned,
dependency-free fixture with an eligible default target on hosted ext4:

```sh
python3 bench/contention.py -n 3 --out bench/results/contention-before.json
JUSTRUST=/absolute/path/to/candidate python3 bench/contention.py -n 3 \
  --expect-isolated --out bench/results/contention-after.json
python3 bench/suite.py compare bench/results/contention-before.json bench/results/contention-after.json
```

Run the baseline with the installed published client, without installing source
over it. Hosted agent code must also be the intended baseline/candidate: a local
client override alone does not replace the binary running on the hosted machine.
Each real Cargo command goes through justrust and keeps its run ID. The harness
writes normal suite results and uploads them through `justrust records`.

The holder is a real hosted integration test with an explicit shared target.
It holds Cargo's actual `target/debug/.cargo-build-lock` for 20 seconds and
flushes a readiness marker before the independent test command starts. Only the
holder, warmup, and shared-target follow-up force their target, never the measured
contender. The contender must pass two unrelated unit tests. The holder compares
the shared dependency/fingerprint file bytes before releasing its lock, and an
uncontended follow-up runs both tests against the shared target again.
`--expect-isolated` additionally requires a real slot, less than 0.5 seconds of
reported target-lock wait, and completion while the shared lock is still held.
Overlap uses the holder's original host timestamps in its recorded
`output.jsonl` and the contender's host summary, with a 250ms release margin.
Client result finalization/upload delays are not mistaken for lock wait.
Results record actual filesystem magic and hosted machine identity. Comparisons
reject different fixture bytes, hold protocols, execution modes, controls, or
hosted machines. `--local` is only for diagnosing the harness, not hosted evidence.

The fixture lives under `~/.cache/justrust-bench/work/contention/<content hash>`.
No live Jcode/Desktop files are edited or copied, and no large project target is
created. This is a controlled lock-contention acceptance test, not a claim of
general speedup or a replacement for the comprehensive synthetic gate.

## Measurement policy: comprehensive first, focused when diagnosing

The primary score is **mean agent-visible wait across the session-weighted
synthetic workload**, not `desktop-test-edit` or any other single scenario.
For general speed claims and default promotion:

```sh
bench/suite.py run --synth 1 -n 1       # baseline and candidate, separately
bench/suite.py compare A.json B.json --require-valid  # automation: nonzero if invalid
bench/versus.py run --synth 1 -n 1      # stock vs caches-off vs default
```

Keep the seed, point count, generator/weights fingerprint, snapshots, and
execution mode fixed. Inspect command/change breakdowns for regressions as
well as the aggregate. Do not refresh weights between baseline and candidate.
Repeat measurements when noise or sampling makes a conclusion uncertain.

For `suite.py run --synth` only, an explicit per-command `JUSTRUST_LOCAL`
override and `JUSTRUST_LOCAL_REASON` reach the measured justrust child. For
example, on AC with permission to run controlled local measurements:

```sh
JUSTRUST_LOCAL=on JUSTRUST_LOCAL_REASON=controlled-benchmark bench/suite.py run --synth 1 -n 1
```

The runner still forces `JUSTRUST_REMOTE=0`. An explicit `off` remains `off`,
and an absent override remains absent, leaving persistent client policy in
charge. No policy files are changed. Results record `env.routing_policy` with
the selected override, its source, and whether a reason was supplied, never
the private reason text. This exception does not affect versus/stock stacks,
hosted routing, native defaults, workload fixtures, or CPU-noise eligibility.
Use the same routing policy for baseline and candidate measurements.

Snapshot format 2 retains the exact pinned Git commit in an independent shallow
repository beside each extracted tree. Git-aware tests can inspect the worktree
without sharing the live checkout's configuration, remotes, hooks, credentials,
or history. `on-remote.sh` transfers a commit-and-tree object pack alongside each
archive. Missing packs fail before the snapshot is stamped ready. Format 2 uses
new work directories and records `snapshot_format` in result provenance, so
`suite.py compare` rejects mixing it with older archive-only results. Source
fixups remain visible as worktree changes against the real pinned commit.
Each work directory and result also carries a fingerprint of the exact fixups
and patch bytes. Editing a repair creates a new directory rather than changing
an already prepared snapshot. Comparisons reject different repair fingerprints.

### Explicit pinned PTY fixture contract revision

`pinned-test-runtime-v2-pty-self-exec` deliberately revises the old pristine-test
runtime contract without repinning Jcode `abff94eeb`. Its test-only overlay
`pinned-jcode-pty-self-exec-v1` replaces the unsound fork-in-a-multithreaded-test
helper in `terminal_setup_command.rs`. A fresh self-exec reenters the same actual
named test, installs a controlling PTY using only async-signal-safe pre-exec
syscalls, and acknowledges raw mode before the parent sends input. Real
crossterm decoding, every original test and assertion, and default test
parallelism remain intact. PTY/protocol errors fail loudly, not as skips.
Protocol reads and child exit have a shared 10-second deadline. An unwind guard
kills and reaps the child on failure.

The exact pristine input SHA256 is
`2240d4d344f58e965c75d5f4d98072cd2dddc69bd5ca5bb45bbb50bb522aa1f9`.
The exact patch SHA256 is
`5ced18aa42a5c37331dc9196d5a89fbc33c7cdd5bf0985440d3c267b55ea39d5`.
`bench/pty_fixture.py` fails closed on unexpected input or patch bytes before
applying anything. The overlay runs before the existing environment-state
patches. Version, input path/hash, and patch path/hash are explicit in snapshot
fingerprints, snapshot/cache directory names, report `fixture_overlays`, and
runtime prerequisite provenance. Old-runtime and corrected-runtime results
are not comparable. Apply this identical overlay to both frozen baseline and
candidate, without changing seed, point count, or weights.

Portable integrity guards and concurrent real-PTY acceptance:

```sh
python3 -m unittest discover -s bench -p test_pty_fixture.py -v
python3 bench/test_pty_fixture.py --accept "$JCODE_SCRATCH_DIR/pinned-pty-v1"
```

Acceptance compiles the exact corrected helper plus the two exact pinned decoder
tests using crossterm 0.29.0, then runs 160 default-parallel test processes with
8 concurrent processes (320 real decodes). A separate acceptance-only
instrumented build checks timeout, malformed-readiness, and nonzero-child-exit
failures five times each, including `ECHILD` assertions proving cleanup reaped
the child. Instrumentation never enters measured snapshots. Local compilation
is intentional for access to repeated test executables. This is targeted
fixture acceptance, not a full workload performance comparison.

Complete TUI acceptance additionally exposed a provider/auth environment race:
`command_palette_open_does_not_move_existing_rows` could read different provider
headers in its before/after frames while another test changed credentials. The
separate `jcode-scroll-render-fixture-state.patch` scopes all 30 constructor-
derived environment readers in `scroll_copy_03.rs` with the existing
`with_local_jcode_home` helper, before acquiring render-state ownership. Every
original test body, helper, assertion, and inherited ignore remains unchanged
inside those scopes. The pristine input SHA256 is
`a50c9fb4c0675bf1b39d41a191c3834064d93991d21e6b455097d6c1ea207a66`,
and the patch SHA256 is
`3f6b2c411a28cd26cd929e2787ded1d1cedee972e7df683d8eaab7f9ca75b788`.
Unexpected input fails before patching. Both input identity and patch bytes
participate in snapshot/cache/report fingerprints. `test_scroll_render_fixture.py`
proves the exact scope-only transform, preserves every assertion, and detects
removal of any reader guard, not only the observed failing test.

The versioned `jcode-clipboard-path-lock-v1.patch` adds exactly four acquisitions
of the existing `crate::storage::lock_test_env` guard to the clipboard helper
PATH readers (cat, false, missing binary, sleep). Their sibling ordering tests
already hold that same guard while installing and restoring `StubPath`. Without
reader cooperation, a successful cat spawn can race the temporary stub-only
PATH and incorrectly return false. Assertions, test names/counts, timeout
checks, production code, and test parallelism are unchanged. The sleep timing
assertion begins after acquiring the guard, preserving its spawn-only scope.
Both pristine source and patch SHA256 are pinned in `suite.py`, checked before
snapshot reuse/extraction, and included in the shared snapshot fingerprint.
Apply this fixture identically to baseline and candidate. Earlier failures are
invalid comparisons, not evidence of a performance regression or a passed gate.

```sh
PYTHONPATH=bench python3 -m unittest test_clipboard_fixture
python3 bench/test_clipboard_fixture.py --accept "$JCODE_SCRATCH_DIR/clipboard-lock-v1"
```

The disposable hosted diagnostic compiles the exact corrected pinned helper and
all eight original tests, plus a deterministic lock-cooperation test. For each
reader, the writer owns the shared mutex and installs an empty PATH, reproduces
the original cat failure, observes the reader attempt that exact mutex, confirms
it cannot finish, restores PATH before unlocking, and joins the successful
reader. Only the disposable diagnostic adds lock instrumentation/visibility.
Complete pinned TUI acceptance and a fresh full 40-point seed-1 before/after
comparison remain separate required gates, not replaced by this diagnostic.

### Pinned base global-state fixtures

`jcode-base-global-fixtures-v1.patch` repairs two independent test-global
isolation bugs exposed by candidate point 13 in workflow `44011633084`.
The context-usage estimate fixture constructed its manager while the adjacent
context-cap reload fixture temporarily set the global cap to 10,000 tokens.
Its 12,535-token estimate then reported 1.2535 utilization instead of the
expected low utilization. The estimate fixture now holds the existing
`lock_test_env` guard, uses an empty temporary `JCODE_HOME`, and invalidates
configuration both after switching homes and after restoring the original
home. Restoration runs before releasing the environment lock. The manager
construction, messages, observed usage updates, and every original assertion
are unchanged.

The scheduler's `OnceLock` belongs to the whole process. Unrelated async route
builders legitimately start it, so locking just the two scheduler tests cannot
isolate their initial state. Both original scheduler tests now re-execute their
exact test name in a fresh child of the current test executable. The child runs
the complete original test body and assertions. The parent requires successful
exit and exactly one passing test. No scheduler implementation, timing constant,
production configuration behavior, test selection, ignore status, or suite
parallelism changes. Only test code is patched.

Patch bytes and both original input files are SHA256-checked and included in
snapshot identity. Existing runtime-v4, PTY, scroll, clipboard, and catalog
fixture overlays remain in force, and both comparison arms use this overlay.
Earlier records are not comparable with the corrected fixture identity.

```sh
PYTHONPATH=bench python3 -m unittest test_base_global_fixtures
python3 bench/test_base_global_fixtures.py --accept "$JCODE_SCRATCH_DIR/base-global-controls" --full
```

The acceptance command adds diagnostic callers only in disposable copies. It
reproduces the 10,000-token-cap failure and an already-started scheduler failure
before the patch, then requires the same original assertions to pass after it.
`--full` then removes those diagnostic callers, runs the complete base binary
twice with ordinary parallelism, and runs the full pinned Jcode workspace.
Local execution has an explicit controlled-fixture reason because self-exec
must run the exact disposable binary. These controls are fixture correctness
evidence, not performance evidence or a substitute for normal-parallel full
base/workspace tests and the comprehensive comparison gate.

### Pinned Cerebras lifecycle event ownership correction

Run `44032964275`, attempt 2, candidate point 15 failed the unchanged
`test_tui_cerebras_paste_key_lifecycle_has_no_degraded_success_messages` at
`state_model_poke_03.rs:918`. Its process-global bus subscription received an
unrelated `grok-build` failed `LoginCompleted` event from a cancelled device-login
DNS request. The environment mutex cannot isolate delayed async event producers.
This is fixture cross-contamination, not a degraded Cerebras success to ignore.

`jcode-login-event-fixture-v1.patch` gives only that fixture a private event bus.
A test-support-only thread-local override routes the owning test thread and its
explicitly owned Tokio runtime workers to the same bus. A non-Send RAII guard
restores the test thread's prior routing even on unwind. Worker overrides live
only as long as their runtime threads. The private bus is intentionally retained
for the test process lifetime so `Bus::global()` keeps its existing static-reference
contract. There is no production override without test support, no provider/event
filtering, no reduced thread count, no skipped tests, and no discarded failure.
All original lifecycle handling, assertions, event counts, late-failure checks,
and rendering checks are byte-identical. Original pins and the live Jcode checkout
are unchanged. Strict original-file and patch SHA256 entries in `suite.py` make
this a new snapshot identity shared by both comparison arms. Prior records cannot
be compared to this identity.

```sh
PYTHONPATH=bench python3 -m unittest test_login_event_fixture
python3 bench/test_login_event_fixture.py --accept "$JCODE_SCRATCH_DIR/login-event-controls" --full
```

The disposable stock-1.99 controls invoke the real `start_grok_build_login`
producer on an unowned thread after the Cerebras receiver subscribes. The real
producer's deterministic no-runtime failure uses the same unscoped event variant
as the observed cancelled-DNS failure, without relying on network scheduling.
The uncorrected fixture must fail its original assertion, and the corrected
fixture must pass every original assertion with identical unrelated contamination.
A second control publishes a failed Cerebras login from an owned runtime worker:
the corrected fixture must still fail the original assertion. Diagnostics are
then removed before two full pinned TUI runs and two full runs of each pinned
workspace (`jcode` and `jcode-desktop`) at normal parallelism. Local execution has
an explicit controlled-fixture reason so the exact disposable binaries run. These
are correctness/preflight results,
not performance measurements or permission to promote a compiler default.

Validated stock-1.99 controls on November 17, 2026: original contamination fails
at the original assertion (`20261117-025947531-3708425`), the isolated fixture
passes with the same real unrelated producer (`20261117-030035999-3721010`), and
an owned runtime worker's failed Cerebras login still fails that assertion
(`20261117-030113071-3724441`). Full TUI repetition exposed a separate existing
`test_unicode_math_copy_badge_copies_latex_to_clipboard` failure: the first run
passed only after its automatic single-test retry (`20261117-030124219-3725442`),
and the second failed (`20261117-030156663-3771915`). Neither is evidence of a
clean repeated full-TUI acceptance. That unrelated blocker remains visible and
must be corrected separately before the comprehensive comparison can pass.

### Pinned clipboard capture ownership followthrough

The repeated full-TUI failure above exposed a second independent test-owned
state leak. `helpers.rs` stored `TEST_CLIPBOARD` process-wide, and every
`copy_to_clipboard` call overwrote it, even from tests that did not acquire the
render-state lock. The Unicode-math badge test correctly held that lock and
checked exact copied LaTeX, but unrelated clipboard writers did not belong to
its capture. Merely locking `CapturedClipboard` readers would not protect them
from those writers.

`jcode-clipboard-capture-fixture-v1.patch` makes only the `cfg(test)` sink
thread-owned. It retains the existing mutex, capture/reset behavior, every
copy mutation branch, and the entire production clipboard implementation
byte-for-byte. It edits no test functions or assertions. Strict helper input
SHA256 and versioned patch SHA256 checks feed the same shared snapshot identity
as the login fixture correction. There are no live-source edits, repins,
provider filters, skipped tests, or reduced thread counts.

The original exact LaTeX assertion deterministically fails when the real copy
helper writes unrelated text from a second thread after the badge key handler
(`20261117-031238960-4010042`). Under the overlay the identical contamination
passes every original check (`20261117-031333213-4022917`), while an incorrect
write from the owning test thread still fails that same original text assertion
(`20261117-031341874-4024101`). The overlay was registered only after those
negative/positive/owned-failure controls completed.

```sh
PYTHONPATH=bench python3 -m unittest test_clipboard_capture_fixture test_login_event_fixture
python3 bench/test_clipboard_capture_fixture.py --accept "$JCODE_SCRATCH_DIR/clipboard-capture-controls" --full
```

Both diagnostic harnesses retain exact pinned shallow Git objects and refs when
copying snapshots, excluding only build outputs. Omitting `.git` would invalidate
repository-discovery/version workspace acceptance. A regression verifies these
bytes survive for both sibling repositories. Full acceptance requires two clean
normal-parallel TUI runs and two full runs of each pinned workspace, with additive
controls removed. An automatic single-test retry does not count as a clean
normal-parallel acceptance.

The exact tracked-source-matched, Git-preserved combined snapshot was exercised
on stock Rust 1.99.0 without thread overrides. Both desktop workspace runs passed
all 1,755 tests (`20261117-032906889-468356`,
`20261117-032959257-495668`). Both full-TUI runs failed the pre-existing
subscription scaffold `/login jcode` assertion (`20261117-032446346-308667`,
`20261117-032513101-351938`). Both full jcode workspace runs failed the Anthropic
live-catalog fixture (`20261117-032545127-395025`,
`20261117-032855293-463490`), and the first also failed OpenAI Codex model
availability. These are remaining blockers, not clean broad acceptance or a
performance comparison. No speedup is claimed.

### Pinned auth-reading TUI fixture ownership

Repeated full-TUI runs then exposed two readers of credentials left in the
shared test home. The subscription scaffold cleared runtime environment but
still loaded the previous account's persisted `jcode.env`, hiding its required
`/login jcode` prompt. The Changes widget checked whole terminal rows for an
agent-edit dot, but unrelated persisted provider credentials painted auth-status
dots on those same rows. The assertions correctly rejected the contaminated
screens and are retained without narrowing their scope.

`jcode-auth-reader-fixtures-v1.patch` wraps only those two test functions in the
existing private `with_local_jcode_home` fixture. It removes the subscription
test's now-redundant outer environment lock, because the private-home helper
already owns that lock, and acquires it before the existing render lock. Every
original test statement and assertion is otherwise unchanged. There is no
production change, credential deletion, assertion filter, skip, thread-count
change, or repin. Both exact input hashes and the versioned patch hash are
required before applying the overlay and feed the shared snapshot identity.

Real production credential writers demonstrate the original subscription
failure (`20261117-033102217-502444`) and corrected positive
(`20261117-033205512-518925`). Writing incorrect credentials inside the owning
private home still fails the same original assertion
(`20261117-033222082-520419`). Real saved provider credentials similarly trigger
the original Changes assertion (`20261117-033157916-518121`), pass with private
ownership (`20261117-033213939-519696`), and remain detectable when inserted
inside the owning home (`20261117-033229703-521038`). All six controls completed
before registration. They exist only in disposable diagnostic snapshots, never
in measured source or the live checkout.

```sh
PYTHONPATH=bench python3 -m unittest test_auth_reader_fixtures
python3 bench/test_auth_reader_fixtures.py --accept "$JCODE_SCRATCH_DIR/auth-reader-controls" --full
```

The full mode removes additive controls, runs two normal-parallel full TUI
suites and each full pinned workspace twice, preserves Git metadata, and
collects all failures before returning failure. Isolated automatic retries do
not qualify as clean acceptance. These fixture corrections alone do not prove
a full valid performance comparison or a speedup.

Repeated stock-1.99.0 acceptance of snapshot `a9033278591f` executed both
corrected auth-reading tests without failures. Neither full-TUI run was clean:
`20261117-033506210-545326` required an isolated retry of the Unicode-math badge,
and `20261117-033548708-588223` failed that badge outright. Both full jcode
workspace runs also required badge retries (`20261117-033622753-630754`,
`20261117-033937284-734608`); the first additionally retried a mermaid renderer
fixture. The harness correctly returned failure for all four runs rather than
accepting those retries. Both desktop workspace runs passed 1,755 tests without
retries (`20261117-034030102-794059`, `20261117-034122856-820797`). The latter
waited on another build's target lock, so these are correctness results, not
performance evidence. The remaining badge contamination still blocks broad
acceptance and is not concealed by these narrow ownership corrections.

### Pinned Unicode-math terminal capability ownership

The residual badge failure was not another clipboard mismatch. A disposable
`catch_unwind` wrapper printed the original panic payload directly to stderr,
without installing or modifying any global panic hook. Under the exact
`jcode-isolated-v4` context, `20261117-035250804-1318635` failed the original first
assertion, `math frame should get a badge`, and showed `↻ rendering math...`.
The wrapper was removed after diagnosis. Earlier inherited-context diagnostic
runs were not gate-equivalent evidence and do not establish new gate failures.

Sibling pinned tests legitimately enable the process-global video-export image
capability. With a real installed TeX toolchain and a cold private cache, the
Unicode fixture then requests an asynchronous image instead of the Unicode math
frame it intends to exercise. The original test never owned its terminal
capability. `jcode-unicode-math-fixture-v1.patch` wraps only that one test in the
already-existing thread-local `with_image_protocol_override(Some(false), ...)`
helper. Every original statement and assertion is byte-identical inside that
scope. No production renderer, scheduling, clipboard behavior, protocol helper,
assertion, test count, or thread count changes. Strict original input and
versioned patch hashes feed the shared snapshot identity.

A real `set_video_export_mode(true)` call from a second thread deterministically
causes the original missing-badge assertion (`20261117-035638741-1409204`). The
identical global contamination passes all original assertions with the narrow
scope (`20261117-035722823-1411251`). An incorrect clipboard write from the owning
thread still fails the original exact LaTeX assertion
(`20261117-035731416-1411725`). All three controls completed before registration.
They run only in disposable snapshots, with pinned Git metadata preserved and
stock Rust 1.99.0 under a verified isolated-v4 child HOME.

```sh
PYTHONPATH=bench python3 -m unittest test_unicode_math_fixture
python3 bench/test_unicode_math_fixture.py --accept "$JCODE_SCRATCH_DIR/unicode-math-controls" --full
```

The full mode removes all additive controls and requires two clean normal-
parallel TUI runs and two clean runs of each pinned workspace. It gathers every
failure, rejects automatic isolated retries, and makes no speedup claim.

A final tracked-source audit caught an acceptance-harness error before treating
the first combined loop as valid: reconstructing this whole file from the raw
pin had discarded earlier registered fixture wrappers in other tests. That loop
is not exact registered-source acceptance, regardless of its individual passes.
The corrected controls retain the prepared file and add/remove only the two
Unicode capability scope lines. All owned full acceptance harnesses now restore
the complete registered overlay stack and verify every tracked source byte and
both pinned Git HEADs before full tests. Regressions reject a lost prior overlay
or changed HEAD. Earlier auth-reading diagnostics likewise must not substitute
for this final exact-stack verification.

The corrected harness then verified every tracked source byte and both pinned
HEADs before and after six stock-1.99.0 acceptance commands on registered
snapshot `bf59101d35b8`. Both full TUI repeats passed cleanly with no retries
(`20261117-040646055-1694119`, `20261117-040723904-1735753`). Both desktop workspace
repeats passed all 1,755 tests without retries (`20261117-041151510-1932280`,
`20261117-041242634-1958438`). The second full jcode workspace passed all 8,936
tests without retries (`20261117-041109733-1873022`). The first
(`20261117-040755830-1777054`) required isolated retries of two SDK authentication
process fixtures: both had reported `JcodeNotFound` while starting their local
login executable. The strict full harness returned failure for that remaining
independent blocker. Thus the Unicode and login fixture corrections have clean
repeated TUI acceptance, but this run does not establish clean repeated full
workspace acceptance or a valid performance comparison.

### Pinned SDK executable fixture publication

`jcode-sdk-spawn-fixture-v1.patch` moves the exact Python script bytes from
`auth/tests.rs` into a test-only, executable source fixture. Each invocation
retains its private temporary `JCODE_HOME`, mode files, arguments, timeouts and
original assertions. It does not change SDK production spawning or retry it.
The registered overlay includes the original Rust input digest and patch digest;
Git applies the new script with mode `100755`.

Whole parallel SDK diagnostic run `20261117-041541910-1970698` exposed the raw
spawn error behind `JcodeNotFound`: OS error 26, `ExecutableFileBusy` / `Text file
busy`, for the generated `fixture.py`. A retained writable handle reproduced
that original failure in `20261117-041854626-1985882`; the immutable script passed
the real OAuth callback flow under the same control in
`20261117-041855609-1986274`. Disposable production instrumentation was diagnostic
only and must not enter the registered snapshot. These controls do not establish
clean whole-workspace acceptance or a valid performance comparison; exact-stack
SDK and workspace acceptance remain separate gates.

### Pinned terminal Responses fixture protocol correction

`jcode-terminal-websocket-catalog-v1.patch` corrects the loopback server in
`abff94eeb`'s `openai_tests/persistent_terminal.rs`, not the provider transport.
`complete()` calls `model_id()`, which can spawn
`refresh_openai_model_catalog_in_background()` for an unknown model.
API-key discovery uses HTTP `GET /v1/models` on the same overridden API base as
Responses. The fixture incorrectly assumed its next TCP accept was always a
WebSocket. Discovery can reach the listener before the replacement Responses
connection even while the test holds the environment mutex, because the
background task runs inside that scope. This explains the second
`accept_async()` failure `Protocol(MissingConnectionUpgradeHeader)` in full
workspace run `20261116-161006451-17714157`, benchmark workflow `43894032344`.
It is not evidence of a Responses HTTP fallback, clipboard race, or PTY issue.

The correction reads without consuming the handshake, serves only the exact
catalog GET with a valid HTTP response containing the fixture model, then
accepts the exact Responses WebSocket endpoint. Malformed upgrades and other
paths, including HTTP Responses POST fallback, still fail. The added regression
forces catalog-first ordering without relying on global catalog freshness. It
first proves the legacy accept reproduces the exact missing-Upgrade error,
then requires the corrected server to finish catalog discovery and accept the
Responses frame. All original test bodies, semantic assertions, two-second
completion deadline, error frames, cursor/input checks, and parallelism remain
unchanged. Only the two public-terminal server accepts are replaced.

Both pristine input and correction SHA256 are pinned in `suite.py`; snapshot
reuse/extraction fails closed on mismatches, and both sides use the same new
fingerprint. `jcode-prefix-websocket-catalog-v1.patch` applies the same strict
connection classifier to all three accepts in `persistent_prefix.rs`. Four-CPU,
stock-1.99 execution exposed the identical catalog race in that fixture after
the terminal correction (`20261116-163611844-1234319`). This follow-up changes
only those accepts: every prefix/input assertion, response frame, test body,
and deadline is byte-for-byte unchanged after reversing the three substitutions.
Its pristine input and overlay have separate pinned digests and contribute to
the shared snapshot identity. `jcode-openai-endpoint-fixture-lock-v1.patch`
protects the default endpoint assertion in `models_state.rs` with the same
existing environment mutex used by override writers. It removes the three API
base override variables only within that test and restores them before unlocking.
This fixes the preflight failure in workflow `43990941413` without changing any
endpoint, credential-shape assertion, or production request routing. Its input
and patch bytes are separately pinned as well.
Integrity and exact preservation tests run with:

```sh
PYTHONPATH=bench python3 -m unittest test_terminal_websocket_fixture test_source_sync_gate
```

`ci/check-pinned-runtime.py` now requires two complete OpenAI provider unit-suite
passes and the exact `test --workspace` command, after the existing Bedrock
checks, before either expensive forty-point measurement begins. A failure
preserves diagnostics and stops the gate. No test filters, skips, thread-count
reductions, retries that relabel failure, or reduced benchmark points are added.
A passing fixture/preflight is not a full comparison: the full gate remains
unmet until fresh valid seed-1, n=1, forty-point results exist for both unchanged
client revisions and `suite.py compare --require-valid` accepts them.

The credited patches currently restore Desktop's visible reload camera position
(`764e429`, retaining the original viewport assertion) and import Jcode's existing
description-consent/schema repair (`2474a4f81`, without removing consent text or
raising the token cap). A separate portable-font repair enables
`rust-embed/debug-embed` for Desktop's math fonts, including the lockfile edge.
Without it, debug artifacts read fonts from the original compiler machine's
registry path instead of carrying their bytes, so shared-cache hits can render
text instead of glyph paths on another machine. The original SVG assertions
remain unchanged. App-core fixture repairs keep the empty skill registry outside
project overlays, place the destructive-command fixture outside the intentional
system-temp allowance, and isolate/invalidate process-global wake/hook test
configuration (wake locking credited to `b82768c61`). They change neither
production command-risk policy nor test assertions, threading, or timeouts.
The two tab-layout fixtures settle their existing camera/tab animation helpers
before sampling geometry, following `ae6a7d4`. Their original assertions remain
intact. This avoids measuring wall-clock tween progress as a layout regression.
Animation settlement alone does not isolate header geometry: a concurrent global
updater action can widen the version pill and shift centered tabs. Both the hint
and row-click fixtures also participate in the existing updater test mutex. An additive,
state-restoring test demonstrates that independent width input, with the
original hint assertions and default test threading preserved.
For automation, synthetic `compare --require-valid` exits nonzero for incomplete,
noisy, failed, or mismatched results. Ordinary `compare` retains its human-report
exit behavior, so a printed blocked comparison alone is not an acceptance gate.
For bounded automation, use `run --synth 1 -n 1 --stop-on-invalid`: after the
first completed point with measurement errors or noisy samples, the runner
restores sources, saves and uploads the original evidence, and exits nonzero.
The requested point count remains intact, so a partial run cannot pass strict
comparison. This opt-in mode cannot resume historical points and does not
retry, discard samples, or relax noise thresholds. Default runs continue collecting
diagnostic coverage. A completed run still needs `compare --require-valid`.
These repaired workloads cannot be compared with the
earlier failing fixtures as a speed claim.

Run `python3 bench/suite.py preflight` on the machine executing the tests before
starting a broad run. Pinned tests require the `sqlite3` executable, not merely
the SQLite shared library. Supply it explicitly on `PATH`, optionally from a
verified private package extraction. The harness never installs packages or
changes shared configuration. Synthetic runs check this before toolchain
installation or compilation. For application test isolation, select
`JUSTRUST_BENCH_RUNTIME_CONTEXT=jcode-isolated-v4`. Each command gets fresh
application HOME/XDG state, while explicit or implicit `JUSTRUST_HOME`,
`CARGO_HOME`, and `RUSTUP_HOME` stay fixed outside that temporary home.
This preserves installed owned toolchains, registry and dependency caches,
and recording state across commands. Version 1 failed to preserve an implicit
`JUSTRUST_HOME`, triggering repeated compiler installation and racing temporary
home cleanup. Version 2 forced `JCODE_HOME`, overriding pinned tests' own
per-test `XDG_CONFIG_HOME` and leaking saved provider configuration between tests.
Version 3 relies on private HOME/XDG paths without injecting `JCODE_HOME`.
Version 4 retains only explicitly configured caller Git author/committer names
and emails, resolved before HOME isolation. It does not retain Git credentials,
hooks, signing, dates, repository overrides, or arbitrary configuration. Missing
identity remains missing. The clean release-gate runner exports an ephemeral
identity from the exact pinned Desktop commit author using
`bench/git_fixture_identity.py`, with a source-SHA receipt, without writing user
or global Git configuration. This lets unchanged version fixtures make real
commits inside their temporary repositories.
New runs reject obsolete selectors, and comparisons reject mixing policy versions.
Results retain the executable's version and SHA256
(not its private path), and comparisons reject changed prerequisite provenance.
Build/test children run with umask `0022`, without changing the parent shell's
umask or relaxing the project's directory-permission checks. For client-side
`--remote` named runs, verify prerequisites on the actual guest as well.

Focus experiments with a named suite scenario (`bench/suite.py list`), a
component factor (`bench/factors.py list`), or an additional candidate
`--stack NAME:K=V,...` in versus. Such results support scoped claims only,
not a claim that justrust as a whole got faster. The historically named
`reference-loop` / `desktop-test-edit` is one warm filtered-test diagnostic.

The synthetic workload is broad, not universal: supplement it with relevant
cold-build, contention, hosted-mode, and correctness checks. See
`bench/synth/README.md` for coverage gaps. If the comprehensive comparison is
blocked, say so explicitly rather than substituting one convenient loop.
Real-usage trends remain the reality check, not a controlled attribution test.

## Slow-run inventory and public artifact diagnostic

`python3 bench/slow_runs.py` reads all recorded runs, reports missing/malformed
coverage, and ranks strictly-over-10-second runs separately from client-side
remote waits. See `bench/SLOW-RUNS.md` for the current optimization queue.

The opt-in `justrust-public-cache-cap` scenario pins the actual 96 MiB
incompressible public artifact regression test. It preserves publishing,
fetching, hash verification, and rejection by the smaller private-cache cap.
Compare development compression settings without changing the client crate:

```sh
python3 bench/suite.py run justrust-public-cache-cap --toolchain nightly-2026-10-08 --miniz-opt-level 0 -n 3 -o bench/results/cap-before.json
python3 bench/suite.py run justrust-public-cache-cap --toolchain nightly-2026-10-08 --miniz-opt-level 3 -n 3 -o bench/results/cap-after.json
python3 bench/suite.py compare bench/results/cap-before.json bench/results/cap-after.json
```

Use `--remote` on both sides for hosted measurements. These are warmed test
runtime diagnostics, not cold-compilation or comprehensive workload results.
Keep execution mode and client identity identical. Noisy comparisons remain
uncontrolled even when ranges do not overlap. `--miniz-opt-level` is explicit
Cargo configuration recorded in commands and provenance, not a compiler flag.

## Failure-heavy rewrite test diagnostic

`python3 bench/suite.py run test-retry-contention -n 3` measures contention
between eight test binaries. Each has nine deterministic 400 ms failures and
one passing control. It disables splitting, fixes the pool at eight jobs and
libtest at 16 threads, and preserves all 72 failures and eight passes. This
isolates exclusive confirmation serialization, not compiler performance.
Compare the installed baseline and candidate with `JUSTRUST=/absolute/path`
and `bench/suite.py compare`, keeping execution mode identical. Local execution
is intentional for this controlled scheduler diagnostic.

`suite.py run --remote` stores pinned snapshots under
`~/.cache/justrust-bench/work` by default. Local runs retain
`~/.justrust/bench/work`. Hosted GC intentionally refuses source roots under
protected `.justrust`, `.cargo`, `.git`, or `target` components, so copying
the local benchmark location to hosted builds is not supported. An explicit
`JUSTRUST_BENCH_WORK` override remains available in either mode and must select
an authorized source location for hosted runs. No protection is bypassed.

`python3 bench/suite.py run test-retry-storm -n 5` isolates confirmation
overhead with a pinned, dependency-free fixture: 32 intentionally failing
tests each sleep 200 ms, plus one passing test. The fixed libtest thread count
is 16. Warmup populates the failure history, making subsequent runs split
failed and passing tests. The comparison must preserve all 32 failures and
the passing test. This is a synthetic mechanism test, not a rewrite speed claim.

`python3 bench/suite.py run rewrite-lib-tests -n 2` runs the library tests
from a pinned `~/justrust-clean-room` commit. It is explicitly opt-in, does not
edit the active rewrite checkout, and expects test failures in that snapshot.
The warmup populates test history so measured runs exercise failure-prioritized
parallel splitting and isolated failure confirmation. Keep the snapshot, test
flags, warmup count, and execution mode identical on both sides.
Debug information is disabled for this warmed, no-edit diagnostic to bound
local artifact size; the snapshot's optimization level is unchanged.

This diagnoses retry overhead, not compiler performance or general session
speed. Still run the comprehensive synthetic workload for regression coverage.

## Explicit native compiler identity (local synthetic runs)

Use `suite.py run --toolchain SPEC --toolchain-identity PRIVATE_JSON` when two
owned compiler builds report the same upstream `rustc -vV`. This opt-in requires
an already registered toolchain in an isolated `JUSTRUST_HOME`, local `--synth`,
and no `--resume`. It does not change the legacy result format without the flag.
The bounded (64 KiB) JSON manifest has exactly `schema: 1`, `toolchain: SPEC`, and
`artifacts`. The latter contains all six roles `rustc`, `cargo`, `driver`,
`rustdoc`, `clippy-driver`, and `cargo-clippy`, each with exactly `relative_path`
and a lowercase 64-digit `sha256`. Executables use `bin/<role>`; Cargo may use
`bin/cargo` or `bin/jr-cargo`; the driver names its `lib/librustc_driver*.so`.
All resolved files must remain inside the selected installed/staged prefix.
Manifest paths stay private. Results expose role hashes, marker hash, and hashed
invocation records, not the manifest's machine-local paths.

Keep A and B in separate private homes and separate `JUSTRUST_BENCH_WORK` and
`JUSTRUST_VERSUS_WORK` directories, even with the same declared SPEC. Do not
share target/dependency/workspace caches between different compiler bytes.
`justrust toolchain jr-install FULL_SYSROOT --cargo-from nightly-2026-10-08
--no-default` registers a complete matched compiler/helper prefix in the private
home without changing machine defaults. Copy the trusted official Cargo donor
into that private home's toolchain registry first. For donor `bin/cargo`, set
`JUSTRUST_CARGO_FORK=0` on both runs. Do not substitute stock helpers into a
partial native prefix or invent an installation marker.

The runner hashes declared compiler/driver/helper files before and after each
invocation, and audits every pre-build, switch build, and measured build's
`meta.json`: explicit toolchain, local execution, and exact selected compiler and
Cargo paths. Missing records, fallback, substituted binaries, or loader overrides
(`LD_LIBRARY_PATH`, `LD_PRELOAD`) reject the demanded run. Results retain overall
before/after identity plus per-invocation audit hashes. This proves **declared
prefix files and recorded selection**, not mapped-memory identity or that a
compiler executed during a no-op/cache hit. Clippy helper hashes likewise do not
prove a particular helper was loaded.

An optional manifest `sysroot_target`, for example `x86_64-unknown-linux-gnu`,
requires nonempty `libstd-*.rlib`, `libcore-*.rlib`, `libproc_macro-*.rlib`, and
`librustc_literal_escaper-*.rlib` inside that prefix before
every invocation. This is a completeness check, not attestation of all library
bytes. Retain a separate donor/library hash inventory and actual compile/link/run
smoke evidence when assembling a prefix. Matched comparisons require the same
declared target. With explicit output names, attested runs keep separate partial
files adjacent to the complete output path as `<output>.partial.json`, preserving
earlier failures. This applies to every synthetic run with explicit `--out`, not
only attested runs. Without `--out`, the default remains
`bench/results/partial/synth<seed>.json`.

Synthetic `--resume` fails closed unless the checkpoint binds the same executable
and compiler/Cargo bytes, measurement home, effective stack environment, toolchain,
runtime policy, sampling settings, snapshots, and noise controls. Private paths
and effective environment values are hashed rather than copied into checkpoints.
Legacy checkpoints without this binding cannot resume. A mismatch raises an error
without replacing the evidence, so choose a new output path for a different run.
Matching resume retains failed and noisy points, and does not make them valid for
comparison. New runs atomically initialize an empty checkpoint before point zero,
so an interrupted pre-build cannot leave an older run's points behind.

The suite's `system` label means no explicit toolchain pin, not necessarily stock
Rust: the client may select its cached service policy or newest active local jr
toolchain. Checkpoints therefore also bind the policy's toolchain/protocol and
the installed and staged candidate inventory, including installation markers,
`jr-cargo`, compiler driver libraries, and codegen backends. A policy timestamp
refresh alone is harmless, but changed selection inputs or candidate bytes reject
resume. This deliberately conservative inventory avoids guessing which native
fallback the client will choose.

New measurements record `foreign_rustc_policy` in environment provenance. The
live-process policy excludes only proven `/proc/<pid>/stat` zombie/dead states
`Z`, `X`, and `x`. Sleeping, blocked, stopped, and runnable compilers still count.
Discovery, read, identity, or state failures abort with unknown coverage instead
of becoming zero. Comparisons reject mixed policies, so apply this consistently
to both sides of a new pair, never retroactively to old runs.

Counted synthetic/versus samples now record `noise_policy` and measure CPU busy
tick deltas across the actual invocation, subtracting its waited process-tree
user/system CPU. The first eight `/proc/stat` fields exclude double-counted guest
time, idle and I/O-wait are not busy, and steal time remains conservatively
external contention. Unknown or invalid coverage stays noisy. The four-core
threshold and foreign-compiler rule are unchanged. `load_before` remains a raw
diagnostic, not a noise verdict: prebuilds and previous commands increase that
one-minute average even when no other work is running. Named suite samples keep
the recorder's other-CPU accounting. Comparisons reject changed noise methods or
thresholds, and old noisy results are never reclassified.
The pinned recorder's raw sampled rustc count
may still include zombies and is retained unchanged. A zero live-before count
does not imply zero sampled legacy count or a quiet overall CPU window.

Hashing is outside measured intervals but warms compiler/driver OS page caches.
Compare only A/B runs using the same attestation protocol; `suite.py compare`
rejects attested versus legacy-unattested results. A cold target directory is
**not a cold OS page cache**. Keep normal seed/40-point/weights/source/mode gates,
inspect all regressions, and do not overlap measurements with compiler bootstrap.

## System 1: rolling log, `bench/trend.py`

Mines Jcode session history (`justrust history --dump`) for every foreground
`check`/`test`/`build`/`clippy` call an agent made in the three repos, with
the wall time it was blocked, from September 2026 (before justrust) onward.
Baseline = everything before 2026-10-07, when agents switched to justrust.
Also reads `~/.justrust/runs/*/summary.json` for the reuse ledger: units
compiled vs fresh, depcache hits and the rustc time they saved, build-script
replays, slot refreshes. Run `bench/trend.py update` now and then and commit
`bench/trend/` (aggregates only). Real usage, not controlled: the work mix
changes, so read the same-command table and System 2 for causes.

## System 3: stock toolchain vs justrust, `bench/versus.py`

```sh
bench/versus.py run                   # every warm workload on every stack (add --cold for fresh-dir)
bench/versus.py run reference-loop -n 8
bench/versus.py run --stack jr-rustc:RUSTC=$HOME/justrust/toolchain/rustc/build/host/stage1/bin/rustc
bench/versus.py report                # rebuild VERSUS.md from the newest result
bench/versus.py compare A.json B.json # same stacks, two dates or justrust versions
```

One scoreboard: the same agent workloads (reference loop, check, first
type error, deep edit, no-op, small crate, cold checkout) run on three
stacks, round-robin with a rotating order on the pinned snapshots:

- `stock`: `/usr/bin/cargo` + system rustc, no justrust anywhere.
- `jr-nocache`: justrust with every cache off. `stock -> jr-nocache` is
  what the owned toolchain, forks and integration buy without caching.
- `justrust`: defaults, with a private depcache warmed by the warmup round.

An extra `--stack NAME:K=V,...` is a candidate component (a forked rustc,
another linker) on top of justrust defaults.

Besides wall time, every run counts **user-space instructions retired by
the whole build process tree** (`perf_event_open` with inherit, both
hybrid core PMUs). Run to run, instruction counts vary by about 0.1%,
where wall time varies by 5 to 20%, so a forked compiler doing 3% less
work shows up as `instr 0.97` even when wall ranges overlap. Caveat: work
moved out of the build's tree (a resident daemon, a remote host) is
invisible to the count, so read it together with wall time.

## System 2: one factor at a time, `bench/factors.py`

```sh
bench/factors.py list                 # factors, workloads, on/off switches
bench/factors.py run                  # every factor not marked slow (hours: each new config builds cold once)
bench/factors.py run --all            # plus feature-unify, pinned nightly, cranelift
bench/factors.py run mold -n 8        # one factor
bench/factors.py report               # rebuild FACTORS.md from the newest results
```

Each factor is switched off alone with everything else at the default
("leave one out"), on the suite's pinned snapshots, on a workload where it
matters (warm edit loop, cold fresh target dir, package switch sequence, or
two concurrent agents). On and off runs alternate in ABBA order. Loop
variants keep their own warm target dir keyed by the build configuration;
cold caching factors use a private depcache dir. Every sample carries the
reuse ledger (compiled, fresh, depcache hits and saved rustc seconds,
build-script hits, slot-refreshed units). Add a factor whenever a new
optimization lands: give it an off switch and a workload.

## Hosted benchmark lifetime

`bench/on-remote.sh start --name NAME -- COMMAND ...` runs the payload under a bounded
Linux session guardian. `JUSTRUST_BENCH_TIMEOUT` selects a limit from 1 to 86400
seconds (default 21600). Authenticated hosted lease renewal remains enabled.
Use `bench/on-remote.sh status NAME` and `bench/on-remote.sh stop NAME`, rather
than signalling the numeric pidfile or only the initial process group. Nested
`timeout`/Cargo groups can outlive that group.

The private ownership record binds the guest boot, guardian PID, process start
time, and session ID before the payload starts. Stop asks that guardian to
terminate all live members of its session using revalidated pidfds, including
nested process groups, and verifies cleanup before reporting success. Malformed,
changed, stale-boot, or reused-PID ownership fails closed. Legacy runs without
this record require explicit manual ownership verification, not a pidfile
fallback. Payloads must not escape the owned session with `setsid()`.
Original logs/results remain available after stop, and a cancelled or incomplete
run is not a valid comparison baseline.

Named suite and versus cold samples on the build machine use a fresh private
directory recorded as `cold_scratch`. The guardian removes it after verifying
that no session members remain, including after failure, timeout, or stop.
It does not sweep old directories, warm targets, shared dependency caches,
or outputs on a different machine. If the guardian itself is killed or the
machine reboots, its record identifies the scratch for manual inspection.

## The suite: `bench/suite.py`

Use this for any speed claim. It runs the agent edit loop on **pinned source
snapshots**, so numbers taken on different days and justrust versions can be
compared.

Only one benchmark runs at a time: suite, factors and versus all edit the
same extracted snapshots, so each takes an exclusive lock
(`~/.justrust/bench/work/.bench.lock`) before touching them and a second
run waits ("another benchmark holds the snapshot lock"). Do not bypass it
with `BENCH_NO_LOCK=1` unless the runs use different snapshots.
A script that takes the lock itself (`flock` on that file) and then
runs a bench script must export `BENCH_LOCK_HELD=1`, or the child waits on
its parent forever.

```sh
bench/suite.py list                    # scenarios
bench/suite.py run                     # every warm scenario, 1 warmup + 5 runs each
bench/suite.py run desktop-test-edit -n 10
bench/suite.py run --cold              # also the fresh-target-dir scenarios (slow)
bench/suite.py compare bench/results/A.json bench/results/B.json
bench/suite.py show bench/results/A.json
```

Hosted provisional-error experiments use `--remote --hosted-early` with a
named compile-error scenario, for example `desktop-type-error`. Prewarm the
remote analyzer through an admitted build with a machine-local bounded launcher.
The suite only queries it, never starts local rust-analyzer as a substitute,
and requires shown diagnostics confirmed by the final rustc result. Full cargo
exit remains measured. This is not an early-exit or successful-test speed claim.

How it works:

- **Executable identity.** Set `JUSTRUST=/absolute/path/to/justrust` (or
  `JUSTRUST_BIN`) to select a frozen client. Missing, non-executable, empty,
  or conflicting explicit selections fail before installing toolchains.
  Results record `justrust_binary_sha256` outside timed samples and reject
  a changed executable before writing completed suite/versus results.
  `benchmark_repo_rev` is the harness checkout, not the installed client.
  `justrust_binary_revision` is only a declared `JUSTRUST_BENCH_REV`, never
  inferred from that checkout. The legacy `justrust_rev` label remains for
  older consumers, so use the SHA for exact client identity.

- **Hosted timing diagnostics.** With `--remote`, explicitly set
  `JUSTRUST_REMOTE_TRACE=1` to retain existing fixed numeric client trace
  timestamps in each sample's optional `remote_trace.client_elapsed_ms`.
  Newer clients also report `remote_trace.admission_awaited_ms`: identity,
  charge, residual identity wait, queue, and total. These are awaited paths,
  not isolated database execution times. Identity overlaps charge, so do not
  sum all fields. Parsing happens after the timed command exits, adds no
  requests, and never stores raw headers or credentials. Missing, duplicate,
  or invalid fields are omitted. Tracing is not enabled automatically.

- **Pinned sources.** `git archive` of fixed commits of Jcode Desktop
  (+ sibling Jcode) and justrust, extracted once to
  `~/.justrust/bench/work/`. Bumping a pin in `SNAPSHOTS` makes old results
  incomparable. `compare` warns when they differ.
- **Private target dirs** next to each snapshot, so other agents' builds and
  slots never warm or cool the bench state.
- **Unique edits.** Every iteration inserts a fresh one-line edit (for example
  `std::hint::black_box(<n>u64);`), so rustc never reuses a state it has seen.
  Files are restored from a saved pristine copy, never via git.
- **Data from justrust itself.** Each run uses a known run id, and the
  suite reads `~/.justrust/runs/<id>/summary.json` for phases (startup,
  compile, tests), the per-pass split of local crates (frontend, codegen,
  incremental, link), units, and CPU. `JUSTRUST_PASSES=always` is set so
  every crate has the split, except in cold scenarios: units built with
  `-Ztime-passes` are never stored in the depcache. Cold scenarios with the
  depcache on run one warmup first so the cache is filled.
- **Noise.** A sample is `noisy` if another rustc was running at its start,
  or if other processes averaged more than `BENCH_NOISY_CORES` (default 4)
  cores. The table shows the median of all samples and of the quiet ones.
  `--quiet-wait 120` waits for a quiet machine before each sample.
  `compare` only says faster/slower when the min..max ranges do not overlap
  and the median moved more than `--floor` (default 10%: an A/A rerun of
  the same build drifted up to 9%). It also prints justrust's exit
  overhead (agent-visible wall minus recorded wall), which has no compile
  noise.
- **Interpretation choices** (guesses, revisit if wrong): the scenarios are
  the edit shapes agents make most in Jcode Desktop (test body, non-test
  body, dependency body, new pub item, deep sibling-repo edit, type error),
  timed as wall clock seen by the agent. The suite does not cover
  concurrent agents (`sched-contention.sh` does) or remote builds.
- **Results** go to `bench/results/<time>-<rev>.json` with machine,
  toolchain, and pin info, plus the run id of every sample. Commit them.

Scenarios (warm unless marked):

| scenario | what it measures |
|---|---|
| `desktop-test-edit` | historical reference-loop diagnostic: one line in a `#[test]` fn in `jcode-desktop-ui` (118k lines), `test --lib -- fps_counter`, not the overall score |
| `desktop-body-test` | one line in non-test code of the same crate, same test command |
| `desktop-body-check` | same edit, `check` only |
| `desktop-type-error` | edit that adds a type error, `check`: time until the agent sees the error |
| `desktop-type-error-early` | same, with early diagnostics (`JUSTRUST_EARLY=1`, rust-analyzer daemon started untimed). Read the `1st err` column |
| `desktop-noop-test` | no edit: fixed overhead of `test` (should compile 0 units) |
| `desktop-upstream-body` | body edit in `jcode-desktop-ui-core` (a dependency), UI tests |
| `desktop-upstream-sig` | new pub fn in `jcode-desktop-ui-core`, `check`: metadata change cascade |
| `desktop-jcode-core-body` | body edit in `jcode-core` in the sibling Jcode repo, UI tests |
| `justrust-body-test` | small-crate loop: body edit in this repo, full `test` |
| `desktop-cold-check` (cold) | fresh target dir, depcache on: a new agent checkout |
| `desktop-cold-check-nocache` (cold) | fresh target dir, all justrust caches off |

## Experimental Cargo scheduling

`python3 bench/scheduler-sweep.py` runs the pinned suite in OFF/ON/ON/OFF
order with a single experimental Cargo binary. Set an isolated `JUSTRUST_HOME`
containing an already-installed compiler prefix and the candidate `bin/jr-cargo`.
Never use the production `~/.justrust` prefix for this experiment. For example:

```sh
JUSTRUST_HOME="$HOME/bench-scheduler/home" JUSTRUST="$HOME/bench-bin/justrust" \
  python3 bench/scheduler-sweep.py --toolchain nightly-2026-10-08 \
  --out-dir bench/results/scheduler-abba --jobs 24 --samples 2 \
  desktop-cold-check desktop-test-edit desktop-body-check desktop-noop-test
```

The initial experiment uses uniform costs, not unrecorded package hints. Each
segment is an actual `suite.py run`; the final `off.json` and `on.json` are
compared by `suite.py compare`. All samples and contamination flags are retained.
The harness hashes justrust, rustc, Cargo and the installed toolchain marker,
rejects changing identities, and preserves partial completed segments. Every
measured run's actual invocation record must select that private Cargo/compiler,
the requested nightly and job count, and the controlled local route. Missing
records or silent fallback prevent a completed comparison, even if the expected
candidate files remain on disk. It records
`JUSTRUST_CARGO_CRITICAL_PATH`, not private hint paths or arbitrary environment.
This is controlled host-local scheduling evidence, not hosted transport latency,
a proof of a causal compiler DAG, or a reason to promote the default-off scheduler
before real public-interface correctness and performance acceptance.

Add `--require-scheduling-evidence` for a trial that must explain dependency
readiness. Use a scenario that executes dependent units, not a no-op. Each
measured invocation gets a fresh native Cargo graph directory under `--out-dir`.
`justrust graph --manifest` must reconcile one successful scheduler entry per
sample in all four segments. A metadata edge uses the prerequisite's `rmeta`
event if observed, otherwise its completion. A full-artifact edge always uses
completion. Each sample records edge counts, the receipt digest and the interval
from the last declared input becoming available until each dependent starts.
Unit IDs are receipt-local. These intervals are not queue wait, a counterfactual
speedup, or evidence of the scheduler's selected priority. Both arms include
capture overhead. An incomplete trial retains raw graphs for diagnosis but no
comparable arm results, and it does not run `suite.py compare`.

## Committed evidence correspondence

`python3 bench/audit_hosted_evidence.py` audits the committed October 13 hosted
and cumulative documents/results against committed exported run summaries. It
checks full run IDs (including `-pre`), dictionary-key references, suite and
round-robin samples, compiler/host identity, exits, arguments, test counts and
compiled/fresh units where reported. A missing reference or mismatch exits
nonzero. It reads Git and JSON only, with no network or builds.

This checks reporting fidelity, not current runtime correctness or speed. Real
hosted public-interface and pinned end-user acceptance remain separate gates.
`python3 -m unittest discover -s bench` covers both the benchmark runner and
negative audit regressions. See `docs/cumulative-acceptance-20261013.md`.

## Focused scripts

These measure one mechanism each. Keep using them for that purpose:

- `edit-loop.sh`: per-run `justrust show` breakdown of the small-crate loop.
- `sched-contention.sh`: edit loop while cold builds run (the scheduler).
- `depcache-fresh.sh`: fresh-target-dir hits from the shared dependency cache.
- `feature-switch.sh`: dependency rebuilds when switching packages.
- `split-*.sh`: crate split before/after.
- `cranelift/`: cranelift backend comparison.
- `early_accuracy.py`: early diagnostics vs rustc (clean-sweep false positives, mutation corpus). Untimed.
- `ra_spike.py`: raw rust-analyzer LSP latency on the Desktop snapshot.
