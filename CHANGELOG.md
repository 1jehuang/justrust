# Changelog

All notable changes. Versions follow [semver](https://semver.org); while in
0.x, output formats and the `~/.justrust` layout may change in any release.

## Unreleased

- Hosted Linux builds prefer a matching full source mirror over a sparse
  copy with the same manifest. Fresh checkouts can reuse a private dictionary
  for one requested native binary or example, without skipping the build or
  its output. Verified deltas now cover ELF binaries up to 1 GiB. The first
  download is still full. The client keeps up to 4 GiB of dictionaries in
  `~/.justrust/remote/checkout-bases-v1`, pruning entries older than 24 hours
  on use. See [the measured workload](FINDINGS.md#2026-12-27-fresh-hosted-linux-checkouts-of-a-large-debug-binary).

- [Hosted support](docs/hosted-support.md) can now pause or resume a
  one-hour, customer-approved hosted route for a project. A separate
  foreground watch allows a bounded retry of a failed build from the same
  tracked inputs. The operator cannot supply commands or access source
  through the support controls. Existing accounts are not enrolled.

- `justrust macos` adds an offline upload preview and native Apple Silicon
  check, test and release build commands for separately authorized accounts.
  Managed capacity is not generally available. This path never falls back
  to the user's machine or replaces existing Linux cross-builds. See
  [managed Mac jobs](docs/managed-macos.md).

- Hosted Linux can now check, lint, build and compile tests for Apple Silicon
  and Intel macOS without Xcode or a Mac. Portable builds return Mach-O
  executables, including supported `cc` dependencies. `test --no-run` returns
  test executables without running them.
- When only the final link needs an Apple framework, use
  `justrust macos-link prepare` to create a private, checksummed package.
  Inspect it and finish the SDK link offline on a Mac you control.
  Building against Apple headers,
  running the output, signing and notarization remain separate steps.
  See [Build macOS binaries on hosted Linux](docs/macos-linux.md).
- Remote builds and `test --no-run` now fetch artifacts from the mirror used
  by that build, even when a second daemon connects during compilation.
- After an edit, `test --no-run` now returns the selected executables and
  manifest even when it joins or replays a prebuild. A background prediction
  with different connection settings no longer disconnects a foreground build.
- Hosted failure telemetry now correlates failures with their run ID, including
  speculative `-pre` runs, and reports a fixed transport cause and last reached
  phase instead of only `remote_transport`. Typed I/O and malformed-frame causes
  survive the daemon-to-client disconnect path. Operator run summaries include
  those bounded labels. No source, raw error text, paths, or compiler output is
  uploaded, and existing telemetry opt-out remains authoritative.
- Fixed speculative `-pre` run IDs being silently rejected by the client
  telemetry validator, dropping their lifecycle heartbeats and summaries.

## 0.1.0-alpha.28

- Background peer-cache warmup now yields between complete cache entries when
  foreground builds arrive. Interrupted or failed transfer windows retain their
  journal position, so yielding does not silently lose pending cache entries.
- Added read-only lock-queue inventory and isolated package-cache lock protocol
  diagnostics under `bench/`. Measured source-sync waits remain separate from
  estimated Cargo lock waits and hosted admission.
- Hosted source-mirror namespaces can be isolated explicitly without changing
  the default transport or source ordering guarantees.
- The owned Cargo source skips optional newer-version suggestions when its
  download lock is busy, preserving core future-incompatibility diagnostics.
  This native Cargo change requires a separately built and activated toolchain,
  not just updating the client.
- These are scoped contention improvements, not a claim of a measured overall
  build-time speedup.

## 0.1.0-alpha.27

- **Contended agent checks and tests can use private build slots on ext4.**
  Reflinks are no longer required for isolation. Busy shared targets use a
  private no-copy slot, while idle commands retain the warm shared fast path.
  Snapshot guards exclude both legacy and fine-grained Cargo writers, and
  explicit target/build directories remain authoritative.
- Portable slot, refresh, capacity, GC, and identical-request join controls
  now reach the hosted machine that owns Cargo's locks.
- Hosted checkpoint verification includes source SHA-256 hashes. Native TLS
  transport support remains subject to explicit operator and per-lease gates,
  with native-only mode off by default and SSH compatibility retained.
- Native artifact downloads drain diagnostics concurrently, avoiding a stderr
  pipe-capacity deadlock while retaining complete failure output.
- Changing hosted native transport policy replaces the sync daemon before new
  work executes, while existing sessions drain without replay.
- Personal dashboards distinguish hosted execution from self-managed remotes.
- Local cache publication uses bounded optional writer admission so background
  cache work cannot indefinitely hold up the build result.

- **Hosted-first is the default: signed-in builds no longer compile on your
  machine.** Builds hosted can run go there whatever the history says,
  debug `build` included, and a hosted failure ends the command instead of
  falling back to a local compile. The output lists what to check, how to
  report a service fault and how to build here (`--local="<why>"`).
  `justrust local on` restores the router and automatic fallback,
  `justrust local off` still refuses every local compile, and
  `justrust local hosted-first` returns to the default.
  `JUSTRUST_LOCAL=hosted-first|on|off` overrides it for one command.
  Without a hosted account nothing changes: builds are local.
- **`justrust feedback --kind bug|idea|question|infra|infra-urgent`**
  classifies a message. `infra-urgent` emails the maintainer.

## 0.1.0-alpha.26

- **The account dashboard (`justrust interactive dashboard`) is redrawn as
  Jcode-style cards.** An overall profile card shows where the wait went and
  a compile profile card splits the compile time. Both follow the filters.
- Active builds are listed in the Runs card. Rows are banded and each run's
  wall time is color coded.
- The build allowance shows how long until it resets (`resets in 17d`), and
  the account card no longer has an empty row.
- A filter menu, readable results and run ages in the run list.
- `JUSTRUST_HOSTED_TUNNEL` set explicitly replaces a connection on the other
  path.
- `justrust split` does not follow directory symlinks when listing sources.

## 0.1.0-alpha.25

- **Hosted builds use justrust's own compiler by default** (`jr-ac20de5e7921`)
  for the build machine's host target. Projects that pin a toolchain, other
  targets, and machines where it cannot be obtained keep nightly-2026-10-08.
- **Hosted builds survive networks that block the ssh ports.** When the build
  machine's ssh port is unreachable, the client connects through an
  authenticated relay on port 443 instead. Host key pinning is unchanged.
  `JUSTRUST_HOSTED_TUNNEL=on|off` forces the choice.
- Build slots seed from Cargo 1.100's per-package `build/` layout, so
  concurrent builds get their own target slot again on current stable Cargo.
- Hosted runs are capped at 30 minutes of wall clock.
- Service refusals are labelled apart from transport failures.
- Prebuild on edit runs on hosted when local compiles are off.
- `justrust profile --by` splits end-to-end wait by command, cargo profile and
  rebuild scope.

## 0.1.0-alpha.24

- **Failed runs report their cause to run history.** Hosted and signed-in
  local runs send a failure class (user code, toolchain, infrastructure,
  interrupted) and a short fixed reason, so the operator dashboard no longer
  shows "cause not reported" for current clients.
- **Why a build stayed local** is shown in the status bar and tooltip.
- Remote status is pushed through local watches and authenticated hosted
  events, with healthy WebSocket keepalives across idle windows.
- Durable hosted sessions pin verified client executable bytes.
- Owned formatters are built and required before installing jr sysroots.

## 0.1.0-alpha.23

- **Dependency-cache misses explain their inputs.** Recorded units compare
  toolchain, flags, environment, dependency artifacts and native libraries
  against a bounded per-package ledger. `justrust cache --misses [DAYS]`
  groups reasons, compile cost, packages and workspace commands. Historical
  records without attribution remain explicitly unrecorded.
- **More informative compiler phase and remote-status reporting.** Compiler
  phase ledgers are available before early replies, and status tooltips
  explain whether local builds require a reason.
- Keep fake toolchain distribution tests independent of the public store,
  and exercise atomic artifact replacement in the extern-hash regression.

## 0.1.0-alpha.22

- **Hosted machines run the fleet version, not each client's build.** On
  connect, the machine installs the advertised release (checksum and
  version verified, 0.9s), so a shared machine and its caches see one
  justrust. A client newer than the fleet, or a failed install, still
  installs its own binary. `JUSTRUST_HOSTED_DEV=1` runs your own build on
  hosted (justrust development; takes effect when the sync daemon starts,
  `justrust remote down` restarts it).

## 0.1.0-alpha.21

- **Hosted dependency cache hits again.** Cargo config env vars
  (`CARGO_PROFILE_*`, `CARGO_BUILD_*`, `CARGO_INCREMENTAL`, ...) no longer
  enter depcache and build-script keys, so they stop splitting the cache.
  serde+regex+anyhow check: 0/18 hits (2.9s) became 18/18 (0.2s).
- **Clients follow the hosted fleet version.** Hosted connects advertise the
  release the fleet runs. A client older than that checks for the update
  right away instead of within 24h.
- **Fixed: update checks stuck on networks that reset IPv4 TLS.** They now
  retry over IPv6, like hosted API requests.
- **Hosted API requests retry over IPv6** when IPv4 connect or TLS fails.
- **Test binaries come back as deltas of each other.** After a remote
  `test --no-run`, a new test binary is sent as a zstd delta against a
  similar one already sent in the same transfer. 24 fresh test binaries:
  143.7 MB in 6.4s became 43.9 MB in 2.8-3.7s. Negotiated, so older hosts
  are unaffected.
- **Source mirrors survive sync daemon restarts.** A restarted daemon (after
  an upgrade or idle exit) resumes the machine's mirror when a token it left
  on the machine confirms nothing changed there, instead of a full
  `--checksum` rsync. For this repository, 15-82s became 1.1-2.0s.
  `JUSTRUST_REMOTE_RESUME=0` turns it off. Before resuming, the daemon
  checks the size of every mirrored file on the machine (about 0.6s for
  95k files).
- **Fixed: a file rewritten during a source push could stay stale on the
  machine.** A rewrite that restores the old mtime and size (`cp -p`,
  `shutil.copy2`), if read mid-copy, left a truncated file there that later
  pushes never corrected. Files that change while being read are now
  retried.

## 0.1.0-alpha.20

- Signed-in local builds are reported to operations history like hosted runs.
- Hosted `aarch64-apple-ios` builds with a managed iOS SDK.
- **Test result reuse.** An agent-mode `test` identical to a passing run
  (same command, environment, justrust binary, and source file stamps since
  that run started) replays its results in milliseconds instead of syncing,
  building and running again. Only passing runs, at most 12 h old, and only
  when the tests take at least 20x the source scan. `--rerun` or
  `JUSTRUST_TEST_REUSE=0` runs them anyway.
- **Waste lines for time outside cargo.** From the end-to-end waterfall:
  queued behind another sync, source push (re-check after a restart or
  reboot), machine link, hosted admission, and artifacts back, each with its
  measured cost and what to do. Quiet under 2s or 15% of the wait.
- **Recurring-cost hints (`habit`).** After a run that paid a slow test or a
  long local rebuild again, the footer names the test or crate, its total
  over the last 7 days in this workspace, and the fix (skip it while
  iterating, `justrust split`). Also in `justrust show`. `JUSTRUST_HINTS=0`
  turns them off.
- **End-to-end wait waterfall.** Every recorded run stores what the caller
  waited for, split into non-overlapping segments that sum to the wait:
  routing, hosted admission, sync (queued behind another sync, machine link,
  source push, confirm), cargo phases on the host or locally, artifact
  return, and reporting. `justrust show` prints it. Older runs get a coarser
  reconstruction, labelled as such.
- **`justrust profile`** totals the waterfall across runs (`--days`, `--here`,
  `--remote`, `--local`, `--measured`, `--json`) and lists the slowest runs.
- **Fixed: test time reported as "after build".** A test binary the runner
  could not hand to the parallel pool (`--test-threads=1`, `--nocapture`),
  and the remainder of a binary whose test ran itself as a child, were
  counted as shutdown time instead of test time.

## 0.1.0-alpha.18

- **Account-linked diagnostic telemetry** uses service-authenticated account
  attribution and the credential scope captured when each event is queued.
  Account changes do not reassign old events, custom endpoints receive no hosted
  credentials, and notices now disclose account linkage when signed in.
- **Structured diagnostics (schema 2)** include run and event IDs, failure and
  routing categories, phase and test timing, cache costs, pinned toolchain IDs,
  and sampling quality. Missing observations remain unknown rather than zero.
- **Early failures** record fixed diagnostic categories for initialization,
  remote setup, execution, and result recording without collecting raw logs,
  source, paths, crate/test names, argument values, or credentials.
- **Best-effort delivery** deduplicates scoped retries and exposes queue and
  authentication outcomes through `justrust telemetry status`. Existing opt-out
  controls remain supported. Collection is not lossless, and old anonymous
  events are not retroactively linked to accounts.
- **Build lifecycle visibility** asynchronously reports authenticated queued,
  running, heartbeat, and terminal states correlated by run ID. Log availability
  describes client-local persistence, not centrally uploaded raw logs.
- **Recoverable local logs** use a bounded client-local JSONL journal with a
  nominal one-second persistence tick, without `fsync`. Interrupted logs can be
  retrieved using the exact run ID. Raw logs are never uploaded, and this is not
  a crash-proof or lossless durability guarantee.
- **Persistence diagnostics** expose fixed-label local recording failures while
  preserving Cargo's exit status.
- **Bounded lifecycle delivery** captures authentication scope when events are
  queued and retries in a detached sender, with at most four attempts and a
  one-second delay between retries. Telemetry status includes local HTTP/curl
  health diagnostics. Delivery remains best-effort.
- **Build provenance** distinguishes source and release builds with a compile-time
  `release_build` marker in structured run metrics.
- Windows sampling bounds process traversal against reused-PID cycles.
  No compile-speedup claim is made for this release.

## 0.1.0-alpha.16

- **macOS clients can install the Linux hosted agent.** Release clients
  download the host architecture's binary from the same GitHub release,
  verify its archive checksum and executable version, then replace the agent
  atomically. This avoids the unavailable crates.io source-install fallback.
- **Active hosted agents survive upgrades.** Each connection pins its running
  executable at a stable path, so another client replacing the installed
  binary cannot break later builds or their recording shims.
- **Remote reconnects** mirror only workspaces requested by the build, while
  invalidating all remembered source manifests before any reuse.
- **Remote diagnostics** include opt-in client phase tracing and slow-sync
  phase breakdowns. No compile speedup is claimed for this release.

## 0.1.0-alpha.15

- Fix the hosted prebuilt-policy regression test so it checks normal costs
  and the host's forced-fetch override without changing global environment.

## 0.1.0-alpha.14

- **Hosted builds on macOS with longer user names work.** The ssh control
  socket used Linux's 108-byte limit; macOS allows 104, so a home like
  `/Users/<17 characters>` made ssh fail and every hosted build ran locally.
- **Hosted fleet at capacity** gets its own message and builds locally, and
  connect polling follows the server's hint (10 s while a machine is being
  created, was 2 s).
- **Remote sync** seeds a new mirror from its public git origin on the
  machine when no mirrored relative exists, and installs dev builds on the
  machine as a zstd patch. The seed no longer needs GNU `timeout` (macOS).
- **Prebuilt store** fetch cost is measured per machine instead of a fixed
  700 ms.
- **`justrust upgrade`** switches plans for subscribers instead of failing.

## 0.1.0-alpha.13

- **Remote builds need a card on file.** The 25 free no-card builds are
  gone. The first month of the $20 plan is free (5,000 builds, card
  required, $20/month after unless canceled): start it at
  [jcode.sh/rust](https://jcode.sh/rust#get-started) or with
  `justrust upgrade`, which now opens the free-month checkout when the
  account is eligible. A build without a card prints one line saying so and
  runs locally. Trial builds used up (`end_trial`) get their own message.
- **`justrust status`** shows where a build runs (local, remote, hosted),
  including remote client builds in flight and their client wall time.
- **waste:** a depcache miss names keyed env vars cargo does not set (user
  env or cargo `[env]`, e.g. `LIBRARY_PATH`) that keep keys from matching
  the prebuilt store.

## 0.1.0-alpha.12

- **Automatic updates.** Release binaries check build.jcode.sh at most
  daily in the background, download the new release from GitHub, verify
  its sha256 and that it runs, and swap it in when no build is running.
  `justrust update [now|status|on|off]`; `JUSTRUST_NO_UPDATE=1` turns it
  off. Source builds only print a notice.
- **Anonymous usage telemetry** (timings, counts, waste kinds, flag names,
  update outcomes, panic locations; never code, paths, or names), queued
  locally and sent in background batches. `justrust telemetry off`,
  `JUSTRUST_NO_TELEMETRY=1`, or `DO_NOT_TRACK=1` turns it off.

## 0.1.0-alpha.11

- **Hosted builds hit the prebuilt dependency store.** The build machine
  downloads every store hit (fetches overlap at 32 jobs), and
  `CARGO_BUILD_JOBS` is no longer part of cache keys (the agent sets it,
  so hosted keys never matched the store). Cold `check -p jcode-tui` from
  a fresh worktree: 529 of 575 dependencies downloaded, 32.4 s on the
  machine (FINDINGS 65).
- The build machine installs justrust from this release on GitHub
  (sha256-checked against your binary) instead of an 11 MB upload over
  your connection: 0.4 s instead of 40-130 s after each update.
- Removing a mirrored worktree no longer sends the next remote build local.
- Windows builds and tests pass again.
- **Remote optimized builds.** `justrust build --release` (or any
  optimized profile, host target) routes like `check`: it goes remote once
  the local build takes over 5 s and stays there while it wins. The binary
  comes back into `target/<profile>/` as a zstd delta against the last one
  fetched (0.1-2 MB, under a second), checked with `ldd` before it replaces
  the local file. Debug `build` and `run` stay local. 1.75x on the justrust
  release edit loop (FINDINGS 45b).

## 0.1.0-alpha.10

- `justrust login` honours `JUSTRUST_NO_TELEMETRY` and `DO_NOT_TRACK` even
  when an earlier install saved an install id.
- The kept-local report includes the command when `JUSTRUST_REMOTE=off`.

## 0.1.0-alpha.9

- **Install funnel.** The installer reports installer_start and
  installer_finish (or the step that failed) with a random install id, OS,
  and CPU arch, and saves the id in `~/.justrust/install_id`.
  `justrust login` sends that id with its sign-in flow id, so an install
  can be followed to its account. No IP is stored, nothing else is sent
  before sign-in. `JUSTRUST_NO_TELEMETRY=1` or `DO_NOT_TRACK=1` turns it off.

## 0.1.0-alpha.8

- **Hosted builds are the remote path.** `justrust login` selects hosted
  builds and switches off the legacy AWS backend. The ssh backend is
  removed. Entitlement is confirmed with the build fleet, so a fleet outage
  is reported as an outage, not an account problem.
- **Operator visibility for hosted builds.** Each remote run reports its
  command, project, client version, machine, and agent session, then
  running/done/abandoned with exit code and wall time. A signed-in client
  that keeps a build local reports why (router rule, remote unavailable,
  billing). Both are detached and never delay or fail a build.
- **macOS support**: real recording, sampling, depcache, slots, and the
  sync daemon instead of plain cargo passthrough.

## 0.1.0-alpha.7

- **Prebuilt store on by default, cost-aware.** A dependency is downloaded
  only when that beats compiling it here, from the store's price list
  (compile time and size per unit) and this machine's measured download
  rate. Quiet 16-core laptop, cold check of 105 popular crates: 19-26 s
  vs 34-35 s compiling; projects the store does not cover are unaffected.
  `JUSTRUST_PREBUILT=off` disables it, `JUSTRUST_PREBUILT_ALWAYS=1`
  fetches every hit.

## 0.1.0-alpha.6

- **Prebuilt store is opt-in again** (`JUSTRUST_PREBUILT=default`, now
  served through CloudFront). Measured on a quiet 16-core laptop, a cold
  check of 105 popular crates took 80-138 s from the store against 36-39 s
  compiling locally, so on by default made such machines slower. It still
  helps on busy machines, small VMs, and CI.

## 0.1.0-alpha.5

- **Prebuilt store hits from release binaries.** The static musl release
  keyed proc macros (and every crate depending on one) by its own C
  library, musl, instead of the host's, so on glibc hosts those units
  never matched the store. The host's C library and glibc version are now
  detected at runtime. Cache keys of proc macros change once for release
  users.

## 0.1.0-alpha.4

- **Public prebuilt dependency store, on by default.** After a local miss,
  dependency units come from justrust's S3 store (popular crates.io crates
  compiled by our fleet with the pinned toolchain), verified before use.
  `JUSTRUST_PREBUILT=off` disables it, `JUSTRUST_PREBUILT=<url>` points at
  another store. Cold check of 43 popular crates: 60-70 s -> 39-43 s.
  Cache keys are portable across cargo homes and symlinked registries
  (scheme 8), and vendored-C build scripts (ring, aws-lc-sys,
  libsqlite3-sys, onig_sys) replay from the store.
- **Test pool.** Test binaries run in parallel, likely failures first,
  slow tests in their own processes, failures under overlap confirmed alone,
  cargo's fail-fast honored. `JUSTRUST_TEST_PARALLEL=0` turns it off.
- **Early diagnostics (opt-in).** `JUSTRUST_EARLY=1` or `auto` keeps a
  rust-analyzer per workspace and prints type errors in ~0.1 s while cargo
  runs. `justrust early start|stop|status`.
- **wild linker for local crates** (`justrust toolchain wild`), falling
  back to the project's linker on any failure. `JUSTRUST_LINKER=off`.
- **jr-cargo**: mimalloc and parallel manifest parsing (no-op `test`
  0.39 s -> 0.22 s with the pinned toolchain's cargo fork).
- Fixes: daemons no longer inherit the caller's file descriptors (held
  locks), remote sync keeps source directories named `target`, remote
  builds size jobs for the build machine.

## 0.1.0-alpha.1

First public release. Linux only.

- **Agent interface.** `justrust check|test|build|clippy|run` take cargo's
  arguments, print errors and failing tests in full plus the first few
  warnings (`JUSTRUST_MAX_WARNINGS`), drop progress noise, and end with a
  verdict and a timing report with detected waste. Exit code is cargo's.
- **Build recorder.** Per-unit rustc timings (frontend, codegen, link,
  incremental cache), rebuild reasons, lock waits, test time, CPU, memory,
  and pressure stalls. `justrust runs`, `show`, `log`, `status`.
- **`cargo` proxy.** `justrust install` records every cargo build without
  changing its output or invalidating caches. Fails open.
- **Per-agent build slots and a shared dependency cache** so parallel agents
  stop contending for the target dir lock (`justrust slots`, `justrust cache`).
- **`justrust split`.** Suggests which code to move into its own crate to stop
  rebuild cascades, from recorded edits and the module graph.
- **`justrust history`.** Mines Jcode session history for cargo calls.
- **Experimental remote builds.** `justrust remote` routes `check`, `clippy`,
  and `test` to an AWS machine or ssh host when measured faster. Off unless a
  machine is configured (`JUSTRUST_REMOTE=off` to force local).
- **Other platforms.** On macOS and Windows, `justrust check|test|build|clippy|run`
  run plain cargo without recording. Other commands are unavailable.
