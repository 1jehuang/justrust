# Verus proofs for justrust's pure core

Separate from the main crate (not a workspace member, no build impact).
Run `./check.sh`: it installs the pinned Verus release if missing, verifies,
and fails with `DRIFT` if a production function a model mirrors changed
(table in `drift.txt`: file, function, hash, model).

## What is proven: `slots::pick_compatible` (`src/slot_pick.rs`)

Slot selection decides which target-dir copy a build leases. Bugs here mean
two builds in one target tree, needless cold trees, or waiting while a slot
is free. For all inputs, Verus proves:

- **Soundness**: a returned slot is in range and its lock probe succeeded.
- **Each slot is probed at most once** (distinct probe log). This is what
  makes the `free` oracle model sound and keeps `busy` an honest count
  (`busy <= slots`).
- **Completeness**: `None` only if every slot was busy.
- **Pick kinds are truthful**: Sticky is owned by this session, Warm is
  seeded and compatible, New is an unused slot number.
- **Priority**: a free compatible owned slot always wins; New/Reused never
  happen while a warm slot is free; Reused never happens while an unused
  slot number is free.
- **Recency**: Warm picks the most recently used free warm slot, Reused
  evicts the least recently used free slot.
- Termination and absence of overflow/out-of-bounds.

Model gaps (deliberate): `owner: String` and `last_used: f64` become `u64`
(production uses `total_cmp`, a total order; NaN is not modelled); closures
become per-slot boolean oracles; `sort_by` becomes max/min selection, which
matches up to tie order. The drift guard hashes the production function, so
edits to it force a re-port. Verification takes about 2 s.

## What is proven: `remote_evict::plan` (`src/evict_plan.rs`)

Choosing which mirrored target dirs to delete on a hosted build disk. For
all registry states, Verus proves: only eligible roots are evicted (no
leases, past grace, `target_of` ok, not in use by another agent); no root
is chosen twice; eviction falls short of `need` only when every eligible
root is already chosen; every eviction except the last was still needed
(no over-eviction); `need == 0` evicts nothing; evictions are ordered
oldest build first, then largest, then registry order, and every spared
eligible root sorts after every evicted one. Model gaps: filesystem checks
and sizes are oracle values; `deficit` (float watermarks) is not modelled.

## Also proven

- **`slots::artifact_hash` / `dir_hash`** (`src/unit_hash.rs`): over byte
  strings, `artifact_hash` returns exactly the leftmost `-`+16 lowercase
  hex+(end or `.`) and `None` only if none exists; `dir_hash` returns the
  suffix after the last `-` iff it is exactly 16 lowercase hex. Bugs fixed:
  `dir_hash` accepted uppercase hex while `artifact_hash` did not (parsers
  could disagree on a unit); `artifact_hash` aborted the whole search when
  a window ended inside a multi-byte char (fixed byte-wise by blossom).
- **`test_reuse::reusable`** (`src/test_reuse.rs`): a stored test result is
  replayed only if it passed, matches the tree key, and is 0..=12h old.
  Bug fixed: a negative age (clock stepped back) used to be accepted.
- **`remote_evict::plan`**: see `src/evict_plan.rs` (never evicts a leased,
  recent, unresolvable or in-use root; coverage; LRU order).

## Worth extending (ranked by bug cost x proof cost)

1. **Cache-key normalization / depcache key derivation** (`src/depcache.rs`).
   Property: injectivity over the fields that affect artifacts (no two
   distinct toolchain/flag sets share a key) and invariance under irrelevant
   inputs. Cache poisoning is the most expensive bug class we have. Port the
   pure key builder over byte sequences; prove the encoding is
   prefix-free/length-delimited.
2. **`artifact_hash` / `dir_hash`** (`src/slots.rs`): tiny parsers deciding
   which units are stale when refreshing a slot. Prove they return exactly
   the 16 lowercase-hex unit hash and never a crate-name fragment. Cheap.
3. **Test selection** (`src/test_reuse.rs`, `test_pool.rs`): prove the
   selected set is a superset of tests whose inputs changed (never skips an
   affected test). Needs a model of the dependency map; medium cost.
4. **Remote admission / eviction ordering** (`remote_evict*.rs`,
   `remote_admission_gc.rs`): prove eviction never removes a leased or
   pinned entry and frees at least the requested bytes when possible.
5. Concurrency (the flock protocol across processes) is better covered by
   the TLA+ models (`src/tla.rs`) than by Verus; keep Verus on pure functions.

Pattern for new proofs: copy the function into `src/<name>.rs` inside
`verus! {}`, replace strings/floats/closures with ints and oracles, write
the ensures as the property you would test, add a hash line to the drift
guard in `check.sh`.
