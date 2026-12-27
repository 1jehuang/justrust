# JustRust in Form: design for an edit-driven toolchain

**The unit of compilation is a changed fact, not a crate, a command or a running
compiler process.** The goal is less time from an edit to the *correct* result,
including the first edit. Form makes decisions and their work inspectable. It
does not make a full graph walk, a remote round trip or a bad algorithm cheap.

This is a proposed replacement architecture and an isolated implementation of
its central edit/check/codegen path. It is not the shipping driver or a port of
rustc. It does not change the existing Rust compiler projects. The initial
reference platform is Linux x86-64. Keep the production toolchain available as a
whole-request fallback until each supported configuration meets the same
external contract. Never feed unvalidated private objects into the old compiler.

See the [platform and Rust compatibility map](COMPATIBILITY.md) for the first
four targets, the difference between producing an executable and running it,
and the tests required before replacing an ordinary Cargo request. There are
two pilot paths: a mutable **Linux x86-64** development image, and an immutable
**x86-64 or ARM64** image for Linux and macOS link and execution tests. The
Form compiler host is still Linux x86-64. Neither path accepts general crates.

## What actually runs

The pilot reads **one complete source file per request**, discovers definitions
and changes in Form, checks the final environment, updates native function
slots, then runs a named entry in the hosted test process. No changed-function
list, pre-tokenized input or symbol numbers are required on this path. For example,
the quote fixture in `files.rs` starts with this source:

```rust
pub fn net_cost(x: u32) -> u32 { line_sum(x) + ship_fee() }
fn line_sum(x: u32) -> u32 { 13 * x }
fn ship_fee() -> u32 { 4 + 3 }
```

Reordering or reformatting the declarations emits nothing. Replacing the last
two expressions with `x * 17` and `7 - 2` changes `net_cost(7)` from 98 to 124
with two checks, zero graph shape recomputations and two slot writes. The
caller needs neither a rewrite nor a relocation. Removing a required function
instead rejects the candidate. Recovery is relative to the last good source.

**Readiness: not usable for a JustRust build today.** The hosted standalone
file probe accepted **0 of 163** committed client Rust files (5,757,273 bytes,
revision `cd87d3c45`). All stopped at syntax/unsupported input. It did not
compile or execute a client crate. Standalone file acceptance would not by
itself establish crate correctness either. No speedup against rustc or the
shipped service has been established.

### Reproduce

From the JustRust root, point `FORM` or `--form` at a Form compiler with the
architecture-v2 assembly-set interface (default: `../form-lang/form`). The
runner checks the pinned profile locally. `run.py` uses hosted JustRust on
Linux x86-64 for all Rust compilation, assembly, linking and test execution.

```sh
python3 -B bench/form-compiler/run.py --check --controls
python3 -B bench/form-compiler/run.py
python3 -B bench/form-compiler/run.py --measure
# Also send only the specified revision's tracked src/**/*.rs as inert
# coverage data in the hosted test package. Do not run corpus functions.
python3 -B bench/form-compiler/run.py --measure --coverage cd87d3c45
# Produce and inspect all four desktop executables (no target execution).
python3 -B bench/form-compiler/platforms.py hosted
# Also require the two supported hosted test routes, given Mac access.
python3 -B bench/form-compiler/platforms.py hosted \
  --test x86_64-unknown-linux-gnu --test aarch64-apple-darwin
python3 -B -m unittest discover -s bench/form-compiler -v
```

### What the timing measures

Confirmation run `20261227-081455821-505202` on hosted JustRust, after the
admission rule was fixed in `13aaeaf6a`. Use `justrust log 20261227-081455821-505202`
for the recorded nanoseconds, totals, wins and work counts. All 22 tests passed.
The **file** rows below report **median / p95 in milliseconds** per sequence,
not per edit. Each sequence starts empty. Six requests means one initial
compile plus five further requests. Each of 36 trials per row runs all three
modes, cycling through all six orders, with no discarded samples.

* **Fresh** starts a new compiler for every request.
* **Rescan** retains the graph and image but indexes the full file every time.
* **Window** retains the same state and compares actual bytes before excluding
  complete matching regions from header scanning. When neither end matches,
  this is a full scan. No externally reported change positions are used.

| Functions | Requests | Change | Fresh | Rescan | Window | Window admitted vs fresh / rescan |
|---:|---:|---|---:|---:|---:|---|
| 4096 | 1 | Cold | 1.438 / 1.457 | 1.440 / 1.456 | 1.441 / 1.452 | no / no |
| 16 | 6 | Two nearby bodies | 0.047 / 0.051 | 0.019 / 0.024 | 0.016 / 0.018 | yes / yes |
| 4096 | 2 | Two nearby bodies | 2.873 / 2.895 | 1.721 / 1.731 | 1.498 / 1.513 | yes / yes |
| 4096 | 6 | Two nearby bodies | 8.649 / 8.690 | 2.841 / 2.852 | 1.743 / 1.770 | yes / yes |
| 4096 | 16 | Two nearby bodies | 22.905 / 23.018 | 5.600 / 5.628 | 2.331 / 2.350 | yes / yes |
| 4096 | 6 | Two distant bodies | 8.619 / 8.643 | 2.831 / 2.861 | 2.831 / 2.845 | yes / no |
| 4096 | 6 | Call redirected | 8.637 / 8.670 | 3.601 / 3.623 | 2.487 / 2.509 | yes / yes |
| 4096 | 6 | Every body | 8.621 / 8.711 | 8.013 / 8.052 | 8.010 / 8.045 | yes / no |
| 4096 | 6 | Mixed, including failure | 8.311 / 8.334 | 3.133 / 3.147 | 2.471 / 2.497 | yes / yes |

The 4,096-function, six-request nearby case reduced median time by **79.8%**
versus fresh and **38.6%** versus rescan. Both resident modes checked and
emitted 4,106 records instead of 24,576. Of 797,658 input bytes, 664,335 were
compared and excluded from header scanning. Moving the *same* two changes to
opposite ends excluded **zero** bytes. The window rule did not establish a
win over rescan there or for dense changes. No cold-start win was established.
Redirecting a dependency required 24,566 shape visits despite only 4,101
emissions. Mixed includes check-only work, a missing name, shuffled recovery,
deletion with caller redirection, and restoration.

The timer includes compiler allocation, a retained copy of each supplied
source, name binding, change discovery, checks, requested builds, memory
protection, entry lookup, a native call and output assertion on each run
request, and teardown. It excludes workload generation, file I/O, process
startup, host compilation, queueing, network sync, returning artifacts and an
application test suite. The fixture generator and expected results are outside
the timer for all modes. The 972 file sessions and 756 lower-level item sessions
are different experiments. The latter (`session` rows) receive individual items
and optionally precomputed IDs. Do not quote their ratios for source files or
pool these synthetic rows into an estimate of agent wait.

After outcome and work assertions, `jrAdmit` independently evaluates each
window comparison. It requires 36 complete pairs, 30 to 36 strict wins, a
strictly lower **sum** of all session times and no p95 increase. A failed test
invalidates the run. The threshold is a conservative pilot reporting rule, not
a statistical confidence guarantee, a production gate or a latency theorem.

## Implemented compiler and trust boundary

* `Window.form`, `Snapshot.form`, `Index.form`, `Names.form`: a session owns
  one immutable last-good source. Compare exact 8-byte blocks from both ends
  without overlap. Round inward to completed items. In particular the first
  closing brace in the matched suffix ends a **potentially changed** item, so
  rescan through that brace. This rule depends on the restricted grammar.
  Carried spans are rebased, never borrowed from a freed source. Compare
  actual span bytes, including partial words. A hash only selects the first
  bucket. Full spellings determine equality. Resolve every header before any
  body. Deletion reserves the name's slot. Undo speculative insertions in
  reverse order on failure, including after a collision or a full table.
* `Parse.form`, `Item.form`, `Check.form`: parse changed spans into fixed
  records. A different spelling of the same typed expression need not emit
  new code. Validate changed records and the old direct users of changed
  signatures in the final candidate environment. Queue each owner at most
  once, even for duplicate edges. Report the lowest invalid stable ID among
  type errors. This is not canonical diagnostic order across different symbol
  histories. Syntax, resource and cycle errors are separate.
* `State.form`, `Arena.form`, `Shape.form`, `Session.form`: journal edits
  before parsing, keep old reverse edges until commit, and propagate changed
  call targets through the old reverse graph. A caller that introduces an
  edge is itself a changed root. Recompute cycle, depth and invocation bounds
  with an explicit stack. `jrRefresh` checks the generation first. A stale
  request cannot revoke a valid image. An invalid current request blocks
  publication without losing pending work or advancing the generation.
* `Emit.form`: `jrBuild` coalesces accepted edits since the last build.
  Direct relative calls target slot `32 * id`. `jrEntry` requires the current
  generation, no failed request, no pending work and a live definition.
  `host.rs` owns the arena, index, source bytes and private memory mapping.
  Mapping permissions alternate between writable and executable under one
  exclusive owner. No pointer escapes a run. This is a test host for closed
  fixtures, **not a sandbox**. There is no persistent process or disk cache.
* `Aot.form`: `jrExport` checks a committed, unblocked generation, supported
  ISA and output capacity before the first store. It always rewrites the
  entire separate destination, including zeroed absent slots, independent
  of the JIT queue. The caller must supply valid, nonaliasing memory. Intel
  reuses `jrEmit`. ARM uses 64-byte slots, PC-relative `BL`, 32-bit arithmetic,
  unsigned comparisons and a 32-byte stack frame. The input and left result
  survive calls in separate spill slots. This is not incremental AOT emission.
  `export.rs` restricts handoff to a closed corpus. The [target oracle](targets/src/main.rs)
  embeds the image behind a single private C entry in ordinary executable
  text. No target-side `mmap`, code rewriting, JIT permissions or host assembly
  translation. Rust supplies the object writer, platform linker integration,
  runtime and an independent evaluation of the same source on each target.

Supported input is a sequence of `fn` or `pub fn` declarations in one flat
namespace. The pilot does not model public exports. File identifiers are at
most eight lowercase ASCII letters, digits or underscores, starting with a
letter and including a digit or underscore. The separate item API uses
canonical `fN` identifiers. Arguments are `()` or `(x: u32)`. Results are
`u32` or `bool`. A body is a literal, `x`, a nullary call, a call passing
`x`, or a single binary expression over two such operands. Supported operators
are `+ - * ^ & | == != < <= > >=`. Unsuffixed decimal literals stop at
2,147,483,647. Use `u32` for larger values up to 4,294,967,295. Literal-only
arithmetic overflow is rejected. Dynamic arithmetic wraps. Comments, strings,
nested blocks, recursion, imports, traits, generics and macros are unsupported.

Capacity `N` for a file is a power of two up to 65,536 distinct committed
spellings over its lifetime. The index allows up to 128 probes. File limit:
16 MiB, item limit: 65,535 bytes, depth limit: 512, dynamic invocation limit:
1,048,576 per root. Rejection is not a judgment that rustc would reject the
program. Fixed storage is `248 + 416N` bytes before page rounding, source
buffers and allocator overhead: 288 bytes per graph slot including queues,
96 per index slot, 32 per code slot. Both old and candidate sources can be
live. End comparisons, copying and span-table walks still take linear work
in file length or capacity. Small emission counts do not mean constant-time
refreshes.

### What Form checked

`run.py` pins `Architecture.form` by digest before requesting assembly. Its
eleven modules specify 73 procedures, their call/effect summaries, control flow
and loop cuts. These constrain **which implementation** was checked. They
do not by themselves prove that the implementation is correct. Seven required
laws add specific obligations:

1. `Policy.form` proves both directions of the signature and publication
   guard conditions under the reflected branch interpretation. It also
   fixes the publication guard's modeled instruction charges, not elapsed
   time. `jrRowEvidence` requires all five comparisons on any successful
   admission path, assuming truthful comparison witnesses and observations.
2. `Session.form` projects the actual `jrBuild` loop onto emission events.
   Given a natural countdown of `n` pending records and terminating memory
   operations and calls, induction yields exactly `n` emissions in `n+1`
   loop visits. This does not prove queue completeness, native instruction
   correctness, memory safety, Rust equivalence or wall-clock latency.

`--controls` changes implementation identities on copies and requires 19
specific rejections. The five AOT controls perturb a backwards branch, an
unsigned comparison, an operand spill, publication and a capacity check.
Two of the original controls also update the flow to endorse the bad behavior:
duplicating an emission or lowering the win threshold still violates the
separate law. The host and harness are trusted for memory, clocks and test
parity. Hosted tests include 180 results against compiled Rust, 128 graph
revisions with 8,192 independently evaluated values, a separate 17-attempt
source replay, failed transactions with unpublished code, collisions and
resource limits. The fixed profile is a review boundary, not a defense
against someone who can also replace the checker, laws or harness.

## Proposed architecture beyond the pilot

The existing clean-room compiler already has a demand-driven graph. The key
production change would be to make the graph survive **requests, processes and command changes**
without keeping a whole type context alive. Check, build, test and editor queries
are different roots over the same revision. Each uses the narrowest projection
of a fact it needs. For example, an ordinary caller needs a callee's signature,
calling convention and symbol, not its non-inlined instructions. Conversely, a
caller that inlined the callee must depend on the body. Never classify an edit as
safe just because it is lexically inside a function.

```mermaid
flowchart LR
  E[Editor deltas or filesystem snapshot] --> S[Immutable revision]
  M[Manifests and target] --> S
  S --> D[Changed definitions and external inputs]
  D --> F[Typed facts and tracked reads]
  F --> C[Check and diagnostics]
  F --> I[Monomorphic instances]
  I --> O[Relocatable function fragments]
  O --> L[Private image for revision]
  C --> G{All required checks passed?}
  L --> G
  G -->|yes| R[Run selected tests or deliver artifact]
  G -->|no| X[Diagnostics, no publication]
  R --> W[End-to-end session comparison]
```

`check` ends at diagnostics, without constructing an image. Work on independent
branches can overlap. A successful root waits for **all** required checks,
including unreachable definitions, build scripts and generated source. A
failure must not become a cached success or expose a previous executable as new.

## Production decomposition (proposed)

| Form component | Unit and reads | Work to eliminate, and the correctness boundary |
|---|---|---|
| Request planner | Cargo-compatible workspace, manifest, lockfile, resolver, features, profiles, target and host inputs | Resolve changed package/feature constraints once. Track negative lookups and build vs target dependencies. Refuse unsupported options rather than silently ignoring them. |
| Snapshot store | Tenant-scoped source chunks, directory listings, generated files and their revision IDs | Maintain a persistent tree updated by edits. Verify the expected parent and reconcile missed events before committing. Send deltas, not a fresh tree per request. A stale base must be rejected, not merged opportunistically. |
| Source index | Per-file tokens, lexical checkpoints, item boundaries and source-location maps | Relex until state and remaining bytes agree. Widen on comments, raw strings, attributes, conditional compilation and changed module boundaries. Reuse semantic facts separately from source positions, while preserving span-sensitive macro inputs. |
| Expansion and resolution | Per-invocation macro outputs, hygiene, module imports, visibility, name bindings and absences | Record actual file, directory, environment, compiler and native inputs. Run arbitrary scripts and proc macros in isolated processes. If reads cannot be made complete or behavior is nondeterministic, rerun them and compare outputs before reuse. |
| Type and coherence engine | Declaration signatures, trait/impl sets, layouts, constants, substitutions and obligations | A new applicable impl can invalidate a previously successful answer even without changing the selected function. Track candidate sets and failed probes. Solve cyclic obligations together with rule-specific cycle semantics, not a generic accept-on-cycle rule. |
| Body engine | Typed bodies, captures, MIR, moves, borrows, drop and unwind facts | Recheck changed owners against their read sets. Mutually dependent facts publish as a group. Never skip required diagnostics on unused code. Changes in generics, const evaluation, async state layouts and opaque types can escape the owner. |
| Instance planner | Reachability roots, vtables, drop glue, monomorphized calls and inlining decisions | Share identical instances by resolved identity, ordered substitutions, target, ABI, optimization and dependency versions. Invalidate removed as well as added edges. |
| Native codegen | Per-instance machine IR, relocations, stack maps, unwind, debug data and object fragments | Use fast direct instruction selection for development. Keep expensive release optimization separate with its own cache keys and quality gates. Never reuse a fragment across incompatible layouts, sanitizer modes, overflow modes or target features. |
| Linker | Stable private symbol slots and versioned code/data pages | Resolve non-inlined calls through reserved locations or veneers. Replace changed pages in an unpublished image. Repack on overflow or changed ABI. Emit conventional objects and fully linked output for external consumers. Maintain symbol visibility, TLS, unwind and native link semantics. |
| Test service | Test discovery, filters, harness, binary revision, environment and working directory | Execute every requested test in fresh process state on the exact image. Sharing immutable mapped pages does not authorize sharing test globals or skipping tests. Respect serial execution and artifact requests. Return diagnostics before optional bulk transfer. |
| Scheduler and storage | Revision-scoped tasks with immutable read sets, cancellation and memory budgets | Co-locate source, compiler and tests. Share identical demand within an isolation domain. Do not serialize unrelated workspaces. Persist bounded facts by dependency identity, not by worker PID. A cache miss uses the ordinary parallel path directly, never a second foreground compiler just to warm the cache. |

### The publication rule

For each fact, store `(identity, rule version, output, [(observed input,
projection, version)])`. Seed invalidation with every changed or removed input,
including formerly absent inputs. Recompute a dirty fact only when requested by
a required root. If a projection is observably unchanged, stop propagation along
that projection. Replace old reverse edges as a transaction, including edges
that disappeared. An untracked read, incomplete negative dependency, incompatible
schema or uncertain equivalence invalidates the reusable result. A digest can
index a lookup but cannot turn an incomplete read set into a complete one.

A candidate is private until its revision, generation and requested roots still
match. A superseding edit cancels obsolete tasks or quarantines their outputs.
Publish by swapping a single generation handle. Pin old images until their
readers exit, never patch executing pages or mix outputs from revisions. Eviction,
crash or disk corruption must lead to reconstruction, not weaker validation.
The pilot has one exclusive owner and a rollback journal. Concurrent readers,
durable storage and remote execution are production work, not implicit features
of that journal.

### Proposed request lifecycle

1. **Open a revision.** Send a workspace identity, expected parent, target,
   profile, requested roots and source-tree changes. The service requests
   only missing chunks. A changed command chooses new roots, not a new worker
   identity. If the parent was evicted, rebuild from an agreed immutable
   snapshot. Never guess at unobserved edits.
2. **Hydrate on demand.** The durable identities are package instances,
   module paths, namespace, definition identity and projection versions, not
   addresses or the pilot's slot numbers. Workers map immutable partitions.
   Start missing dependencies in parallel with local source discovery.
   Do not wait for a separate process to prime a resident cache.
3. **Check and specialize.** A body-only change reruns local analysis. A
   changed interface wakes actual readers. Changes to the impl set, target,
   layout or macro inputs invalidate the corresponding projections, even
   when the edited function's type text did not change. A check-only request
   commits diagnostics and verified facts without paying for a binary.
4. **Publish requested artifacts.** A later test request reuses those facts,
   computes the test-specific instance closure, patches a private image and
   atomically publishes it for the matching revision. Run the requested
   harness in fresh process state next to the image. Stream diagnostics and
   test output. Materialize requested binaries separately from that stream.
5. **Account for every outcome.** On an unsupported construct, run the
   ordinary whole request against the same revision. Charge the attempted
   work and fallback to this session. A disconnected worker may replay a
   pure compile, but cannot silently rerun a test with uncertain side effects
   or claim success without its completion evidence.

### Why it might be faster

* A normal non-inlined body edit with the same call dependencies should touch the
  changed source, its type obligations and one code fragment, with **zero caller
  codegen**. It still has to run requested tests.
* Changing a public signature costs at least the affected consumers. Real
  fan-out is not removable. Count that work and distinguish it from accidental
  crate-wide scans.
* Cold compilation cannot reuse facts that have never existed. Stream
  independent ready tasks, cache immutable dependency artifacts and overlap
  preparation with useful work. Measure throughput, critical path and memory
  separately from the warm path. No fixed speedup follows from this design.
* The graph must not be more expensive than the work it replaces. Batch tiny
  ready nodes by locality, intern identities, put variable-size data in immutable
  arenas, and compare against a contiguous full pass. When a dense edit crosses
  a measured threshold, switch to a full rebuild of the affected partition.

## What would justify replacing the current path?

1. Replay multi-edit sessions through the Form core. Compare every result,
   failure and recovery against independent fresh execution. Mutate a dependency,
   an instruction and a budget to verify the checks can actually fail.
2. Integrate source indexing and tracked names first. Run in shadow on supported
   modules. Treat unknowns as unsupported, not hits. Compare accepted and
   rejected Rust programs, diagnostics, test identities and changed outputs
   against a pinned compiler. A fully clean rebuild of the candidate detects
   incremental bugs but cannot detect a bug shared by both paths.
3. Expand through real crate features, build scripts, macros, standard libraries,
   targets and native links. Gate each newly supported configuration on both
   compatibility and speed. Do not silently split an ABI-incompatible build.
4. Compare the **same** newly shipped candidate and current production baseline
   with a fixed, held-out session mix: short and long edit sequences, cold and
   warm states, upstream edits, simultaneous agents, errors and retries, worker
   loss, check-to-test switches, release builds and returned artifacts. Alternate
   order. Count initialization, sync, queueing, failures and fallback. Report
   total wait, per-workflow p50 and p95, memory, CPU and actual coverage. Protect
   tail latency and short sessions even if an aggregate improves. A small sample
   or missing pair is inconclusive. Revalidate after deployment and expire claims
   when inputs, configuration or workload change.

The acceptance policy and reference cases should live outside the optimizing
agent's patch. Prove properties of the *actual implementation* where supported,
and disclose every remaining trust assumption. A proof of the number of
fragments written is not a proof of a hosted latency or Rust equivalence.
