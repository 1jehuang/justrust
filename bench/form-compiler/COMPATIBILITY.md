# What “works like Rust” must mean for JustRust in Form

**First milestone: the same unmodified project checks, builds, tests and runs
on Linux and macOS, on both x86-64 and ARM64.** A developer should not have to
change a manifest, choose a worker, disable a dependency or give the resulting
program extra permissions. A fast incorrect build is a failure. This is a
contract for the [Form prototype](README.md), not a change to the shipping
client or a claim that the prototype can already build a crate.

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
actual upstream promise, not a desktop test suite or a count of triples.
