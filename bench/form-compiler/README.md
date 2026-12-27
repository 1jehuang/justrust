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

## What is new

The existing clean-room compiler already has a demand-driven graph. The key
change is to make the graph survive **requests, processes and command changes**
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
