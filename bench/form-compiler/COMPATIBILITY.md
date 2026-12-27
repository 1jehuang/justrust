# What “works like Rust” must mean for JustRust in Form

**First milestone: the same unmodified project checks, builds, tests and runs
on Linux and macOS, on both x86-64 and ARM64.** A developer should not have to
change a manifest, choose a worker, disable a dependency or give the resulting
program extra permissions. A fast incorrect build is a failure. This is a
contract for the [Form prototype](README.md), not a change to the shipping
client or a claim that the prototype can already build a crate.

## Four native passes, one narrow test

**The Form-generated instructions ran on all four target combinations.** Each
passed 90,464 comparisons against the same 22 functions compiled by Rust.
This verifies the integer and boolean calling path, not Rust language parity.
The compiler itself still runs on Linux x86-64. No user project is routed to it.

| Native execution | Verified runtime | Evidence from December 27, 2026 |
|---|---|---|
| Linux x86-64 | glibc 2.39 | CI job `161256600267` |
| Linux ARM64 | glibc 2.39 | CI job `161256600238` |
| Intel Mac | macOS 15.8.3 | CI job `161256600173` |
| Apple Silicon | macOS 15.8.3 | CI job `161256600359` |

The [native CI jobs](https://github.com/1jehuang/justrust/actions/runs/52149363454)
passed at `ed9862839` with rustc 1.101.0 (`4fe83d837`): 361,856 comparisons
across four executions of the same test set. Each checked the runner, inspected
the generated executable and ran it. The 704 x86-64 and 1,408 ARM64 instruction
bytes from CI matched the hosted images exactly.

A separate Apple Silicon handoff (`20261227-101056392-1945325`) checked the CPU,
translation status, SHA-256 and code signature of the **Linux-built** Mach-O on
macOS 26.3.1 and ran it without relinking. A second x86-64 Linux link also passed on glibc 2.17,
where the default link failed. See [deployment evidence](#a-working-binary-can-still-miss-the-deployment-target).

**Next milestone:** compile one unmodified library crate and its tests, then
add native dependencies, build scripts and procedural macros in a workspace.
The [existing file probe](README.md#what-actually-runs) accepted zero of 163
JustRust client sources. A new backend does not fix that.

## Four targets, three different machines

| First targets | Binary and ABI | Target-specific tests that must pass |
|---|---|---|
| `x86_64-unknown-linux-gnu` | ELF, x86-64 System V, glibc | Baseline CPU without optional AVX, callee saves and stack alignment, dynamic loader and oldest supported glibc, PIE and shared objects. |
| `aarch64-unknown-linux-gnu` | ELF, little-endian AArch64, glibc | AAPCS64 calls, stack and link register, non-LSE atomics, instruction visibility, TLS, 4 KiB and larger kernel pages. |
| `x86_64-apple-darwin` | Mach-O, Intel macOS | Intel hardware, deployment floor, SDK and framework links, dyld paths, compact unwind and debug symbols. A translated x86 process is a separate result. |
| `aarch64-apple-darwin` | Mach-O, Apple Silicon | Apple's calling convention including reserved x18, frame chain, small and variadic arguments, larger pages, deployment floor, signing and hardened runtime. |

“x86” and “ARM” here mean **64-bit**. Do not infer i686, armv7, arm64e,
x86-64h, musl, iOS or Windows support from one of these rows. Keep Intel Mac
in this first group even when its upstream tier differs. Use the pinned
compiler's actual targets, not a hard-coded claim about the latest Rust tier.
For example, the [Intel Mac target](../../toolchain/rustc/compiler/rustc_target/src/spec/targets/x86_64_apple_darwin.rs)
here allows 128-bit atomics while GNU/Linux x86-64 defaults to 64. The
[Apple ARM target](../../toolchain/rustc/compiler/rustc_target/src/spec/targets/aarch64_apple_darwin.rs)
selects an M1 baseline while GNU/Linux ARM64 uses Armv8-A with outlined atomics.
The shared integer fixture is not permission to cache general code by CPU alone.

* **Client:** where the developer edits, invokes the tool and receives output.
  Test installation, upgrades, project paths, cancellation, offline behavior
  and artifact return there. Client OS is not necessarily the target.
* **Build host:** where the compiler, procedural macros, build scripts and their
  native dependencies execute. A script compiled on Linux sees Linux in
  `cfg!`. It must use Cargo's `TARGET` and `CARGO_CFG_*` for target decisions.
  If it actually needs Xcode, a Linux worker with a Darwin target is insufficient.
* **Target and runner:** the requested program's ABI and the machine executing
  that exact program. Inspect the linked file's format and CPU, then run it
  under the intended OS, runtime and architecture. Record native, translated,
  emulated and not-run separately. Never substitute host tests for target tests.

Start with all four native host/target pairs, then Linux x86-64 producing the
other three, then both directions within each OS. Treat other host/target
pairs as distinct requests with explicit toolchain prerequisites. Test target
inference separately from `--target`, Cargo configuration and custom runners.
For a universal Mac binary, check and run **both slices** before and after the
final bundle and signing step. One good slice does not admit the other.

**Hosted and local support are different promises.** A Linux worker can emit
an Apple program, but it cannot supply an offline compiler for a Mac. Today
the Form checker emits x86-64 assembly for the compiler itself, and the
[host adapter](build.rs) explicitly requires GNU/Linux x86-64. To claim local
support, bootstrap or cross-build that compiler, its assembler/linker adapter
and required libraries for each host. Install in a clean, offline environment.
Run the same positive and negative compiler suite, compare emitted bytes for
each *fixed* target, then build and run the workspace there. A host with no
JIT permission must still be able to use ordinary ahead-of-time compilation.

## What to build and how to tell when it is correct

Use the same source revision, lockfile, inputs, target, profile and toolchain
for three runs: **stock Cargo/rustc**, **fresh Form** and **incremental Form**.
Compare after every edit, including rejected edits and recovery. Stock catches
bugs shared by both Form modes. The fresh build catches stale reuse. Keep
expected results and release decisions independent of the optimizing code.

| Gate | Required comparison | Negative control that must fail or invalidate reuse |
|---|---|---|
| 1. Target selection | Compare `rustc -vV`, `--print cfg --target …`, deployment target, CPU features, data layout, atomics and sysroot. Test a host proc macro plus a target-only dependency in one workspace. | Change only the target, SDK or `-Ctarget-feature`. No host flags in target output or target code in a host process. |
| 2. Language | Replay supported editions and compiler UI, run-pass and run-fail tests. Cover modules, Unicode, macros/hygiene, generics, traits/coherence, const evaluation, borrow checking, drop order, async, unsafe and inline assembly. | Introduce a type error in an unused function, a move after use and an overlapping impl. Compare success, status, diagnostic codes and spans, then fix each one. |
| 3. Cargo and ecosystem | Workspaces, resolver and feature unification, path/git/registry dependencies, overrides, profiles, environment, `--locked`, offline builds, `build.rs`, generated files, proc macros, `-sys` crates and C/C++ build tools. | Change a generated header, remove a `rerun-if-changed` input, toggle a feature or a proc-macro dependency. Verify side effects and rebuilt units, not just the exit code. |
| 4. Code and ABI | Compare values and effects for debug and release, overflow modes, floats, SIMD, alignment, enum niches, aggregates, callbacks, `repr(C)`, variadics, Rust-to-C **and** C-to-Rust. Verify relocations, stack probes, long branches, callee saves and unwind tables. | Mix two calling conventions, force a far call, switch feature baselines or swap a target object. Reject incompatible inputs before loading them. |
| 5. Runtime | Exercise `core`, `alloc`, `std`, allocators, panics with abort and unwind, destructors, backtraces, TLS, atomic ordering, threads, time, files, sockets, subprocesses and signals. Use defined-behavior tests and stress concurrency. | Switch panic strategy, change page size, deny writable-executable memory, or run on a CPU missing an optional feature. No permission workaround or illegal instruction. |
| 6. Link and deliver | Produce requested binaries, libraries, proc macros, tests, debug info and dependency files. Check imports, deployment floor, loader, rpaths, linker scripts, symbols, SDK/framework and native-library versions. Test on a clean machine without the build directory. | Remove an SDK library or use the wrong architecture. A stale executable, unlinked object or unsigned substitute must not count. |
| 7. Developer workflow | `check`, `build`, `run`, `test`, doctests, integration tests, filters, `--no-run`, examples, benches, rustdoc, clippy, editor metadata and JSON output. Compare discovered and executed test identities, stdout/stderr, cwd and exit status. | A failing or filtered test, compile-fail doctest, non-UTF-8 path, case collision, interrupted command and mixed stdout/stderr must stay distinguishable. |
| 8. Reuse and isolation | Compare clean, warm, reverted and concurrent sessions. Cover dependency removals, invalid edits, branch switches, worker loss and cache eviction. Verify the returned artifact and diagnostics belong to the requested revision and tenant. | Change only an environment read, target, compiler, library or signing policy. Corrupt an entry or complete two revisions out of order. No stale publication, tenant leak or duplicate test execution. |

**Release evidence per cell.** Keep the client, build host, target, runner,
compiler and SDK versions, flags, revision, artifact identity, test identities
and fallback reason together. Report `checked`, `object produced`, `linked`,
`ran`, `matched Rust` and `matched after edits` separately. A missing runner
is **unverified**, not a pass. An intentional fallback is compatibility service,
not native coverage. No significant diagnostic, execution or artifact mismatch
is acceptable. Compare observable behavior, not nondeterministic absolute paths,
timestamps or a requirement that different compilers emit identical binaries.

## Implementation order and boundaries

1. **Prove the small boundary first.** Reuse one checked frontend. Separate ISA
   instruction selection from OS-specific packaging. Start with self-contained
   integer calls, then add mixed native calls and real data relocations. Prefer
   immutable ahead-of-time text. A JIT is a separate capability requiring
   per-OS mapping policy, page geometry, write exclusion, instruction-cache
   synchronization and safe lifetime management. Never weaken OS protections.
2. **Move from functions to real projects.** Start with one dependency-free
   library, then a multi-crate workspace with a host proc macro, generated
   source, target-specific C library and tests. Graduate to the JustRust client
   and a held-out corpus including a CLI, async service, native dependency and
   desktop application. Count whole requests, not the fraction of files parsed.
3. **Own the external contract before routing production work.** Resolve
   capability against the entire request before side effects. Until a cell
   qualifies, leave it on ordinary Rust with its configured target, tools and
   runner. Never splice private layouts, metadata or code slots into stock Rust
   artifacts. Do not retry an ambiguous test or build-script execution. A
   genuine program error must remain an error, not trigger a second opinion.
4. **Promote per configuration.** Keep identities for source, dependency reads,
   host, target spec, ABI, feature set, profile, compiler, sysroot, SDK, linker
   and runtime. Share only facts independent of the differences. Once correct,
   measure cold and warm total wait, p50/p95, memory and fallback frequency
   on each platform. Count failed attempts and transfers. No speed claim from
   a different CPU, a subset-only microbenchmark or a missing pair.

## Beyond these four

Next test Windows x86-64 and ARM64 MSVC (PE/COFF, SEH, CRT, PDB, paths and
SDK), Windows GNU separately, Linux musl on both CPUs, and 32-bit x86 and ARM
with their own data layouts. Then address Android and iOS device/simulator
toolchains, WebAssembly browser and WASI runtimes, other Unix systems, RISC-V,
big-endian targets and `no_std`/embedded targets. Derive the long tail from
`rustc --print target-list` for the pinned release, plus custom target specs.
Some provide only `core`, no host tools or no OS. Qualify those against the
[actual support contract](../../toolchain/rustc/src/doc/rustc/src/platform-support.md),
not a desktop test suite or a count of triples.

## Evidence and reproduction

The Form pilot parses [this exact file](targets/src/corpus.rs), first with
one different literal and then as written. The edited session and a clean
session must emit identical instructions. A target Rust program uses its own
compilation of the same file as the oracle: 16 boundary values and 4,096
deterministic samples per function, **90,464 comparisons per execution**.
Tests include every pilot operator, unsigned high-bit values, two nested calls,
forward and backward branches, a nullary call and wrapped arithmetic. The
private call boundary takes a `u32` and a slot offset and returns `u32`,
including normalized booleans. This is not the general Rust ABI.

**Hosted evidence, December 27, 2026.** Source and image checks passed in
`20261227-100223000-1848956` (22 passed, two timing tests ignored). For each
returned executable, `artifacts.py` checked CPU, object format and the exact
Form bytes inside nonwritable executable text. The last column is a **separate
test binary** using those instructions on the requested target. It is not an
execution receipt for the returned cross-linked file.

| Target | Verified hosted link | Hosted test execution |
|---|---|---|
| Linux x86-64 | `20261227-100223923-1849335` | Passed `20261227-100227128-1849829` |
| Linux ARM64 | `20261227-100227272-1849887` | No hosted runner for this test |
| Intel Mac | `20261227-100228795-1850136` | No hosted runner for this test |
| Apple Silicon | `20261227-100229876-1850349` | Passed `20261227-100231117-1850573` |

`platforms.py hosted` performs the links. `--test TRIPLE` additionally requires
the selected target to execute. An unavailable runner fails the request.
The hosted ARM Linux cross toolchain requires target-only emulated TLS and
a matching rebuilt standard library. The native runners do not. These are
different toolchain configurations and their performance is not compared.

The [native workflow](../../.github/workflows/form-desktop.yml) regenerates
one reviewed image pair, then each runner builds and **runs its own inspected
binary** with a stable Rust toolchain and the matching `rustc` host triple. The
two image digests in `platforms.py` are review pins, not dynamically updated
baselines. Reject incomplete, repeated, changed or misordered slot records,
unexpected target results, and translated Mac runs. The checker is for our
own trusted fixtures, not an authenticity check or a sandbox. Keep general
Rust builds on the existing path regardless of fixture results.

### A working binary can still miss the deployment target

The vendored [x86-64 Linux](../../toolchain/rustc/compiler/rustc_target/src/spec/targets/x86_64_unknown_linux_gnu.rs)
and [ARM64 Linux](../../toolchain/rustc/compiler/rustc_target/src/spec/targets/aarch64_unknown_linux_gnu.rs)
targets name glibc 2.17 as their baseline. Both hosted executables above import
**six `GLIBC_2.34` symbols**, including `__libc_start_main`. Neither is evidence
for 2.17. Rebuilding the same Rust functions without Form, the dispatcher or
the build script produced the same six imports on both CPUs (hosted controls
`20261227-100646058-1902608` and `20261227-100649079-1903740`). This is not
unique to Form. To support an older floor, choose a matching sysroot and
native dependencies, inspect `readelf -W --dyn-syms`, then run the delivered
binary on that system. Record the sysroot with the cache key.

**Tested exception for Linux x86-64.** The ordinary x86-64 executable failed
to load under glibc 2.17. Linking the same fixture through the existing hosted
`x86_64-unknown-linux-gnu.2.17` selector (`20261227-100820279-1920991`)
retained the exact Form text. Its highest glibc import was 2.16. That executable
passed all 90,464 comparisons in the same isolated glibc 2.17 userland. This
tests the C library, not an old kernel. Do not extrapolate to Linux ARM64.

Reproduce on Linux x86-64 with Docker and the already downloaded runtime
pinned by [the existing glibc gate](../../ci/check-jcode-glibc217.sh). The
container runs only the inspected, hosted-built fixture and has no network:

```sh
set -eu
runner="$PWD/bench/form-compiler/platforms.py"
dir=$(mktemp -d)
target=x86_64-unknown-linux-gnu
python3 -B "$runner" hosted --target "$target" > "$dir/slots.txt"
python3 -B "$runner" stage "$dir/abi" "$target" "$dir/slots.txt"
(cd "$dir/abi" && justrust zigbuild --remote --release --locked --target="$target.2.17")
python3 -B "$runner" native "$dir/abi" "$target" "$dir/slots.txt"
docker run --rm --pull never --read-only --network none --user 65534:65534 \
  --cap-drop ALL --security-opt no-new-privileges \
  --mount "type=bind,source=$dir/abi/target/$target/release/form-abi,target=/abi,readonly" \
  --entrypoint /bin/bash \
  quay.io/pypa/manylinux2014_x86_64@sha256:2bd80fa8fca6b775a913b7e42fa410c5f2246fb6f7f8f3280b5d562e5ca5d63f \
  -c 'test "$(getconf GNU_LIBC_VERSION)" = "glibc 2.17" && /abi'
```

The [vendored Mac requirements](../../toolchain/rustc/src/doc/rustc/src/platform-support/apple-darwin.md)
are macOS 10.12 on Intel and 11.0 on Apple Silicon. The two hosted Mach-O files
declare those minimums in `LC_VERSION_MIN_MACOSX` and `LC_BUILD_VERSION`
respectively (`llvm-objdump --macho --private-headers`). That is **not** proof
of execution on either oldest OS. Verify actual SDK symbols, deployment
overrides and signing on the destination too.
