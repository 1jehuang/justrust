//! Verified model of `slots::pick_compatible` (src/slots.rs).
//!
//! The production function chooses which target-dir slot a build leases.
//! A bug there means two builds sharing one target tree (corruption),
//! a needless cold tree, or a build that waits although a slot is free.
//!
//! Modelling choices (see README.md):
//! - `free` and `compatible` closures become per-slot oracles (`Vec<bool>`).
//!   The production `free(i)` takes an exclusive flock. Proving that each
//!   slot is probed at most once is what makes the oracle model sound: a
//!   second probe of the same slot from the same process would be the only
//!   way for the answer to change under us.
//! - `owner: String` becomes `u64`, `last_used: f64` becomes `u64`
//!   (production uses `total_cmp`, a total order, so this is faithful
//!   apart from NaN handling).
//! - `sort_by` becomes repeated max/min selection. Same order up to ties.
use vstd::prelude::*;

verus! {

pub struct Meta {
    pub owner: u64,
    pub seeded: bool,
    pub last_used: u64,
}

#[derive(PartialEq, Eq)]
pub enum Pick {
    Sticky(usize),
    Warm(usize),
    New(usize),
    Reused(usize),
}

pub open spec fn idx(p: Pick) -> usize {
    match p {
        Pick::Sticky(i) => i,
        Pick::Warm(i) => i,
        Pick::New(i) => i,
        Pick::Reused(i) => i,
    }
}

pub open spec fn owned(metas: Seq<Option<Meta>>, me: u64, i: int) -> bool {
    metas[i] matches Some(m) && m.owner == me
}

pub open spec fn warm(metas: Seq<Option<Meta>>, compat: Seq<bool>, i: int) -> bool {
    (metas[i] matches Some(m) && m.seeded) && compat[i]
}

/// The session's first owned slot, if compatible, is not free.
pub open spec fn sticky_busy(metas: Seq<Option<Meta>>, me: u64, compat: Seq<bool>, free: Seq<bool>) -> bool {
    forall|j: int| 0 <= j < metas.len() && owned(metas, me, j)
        && (forall|k: int| 0 <= k < j ==> !owned(metas, me, k))
        && compat[j] ==> !free[j]
}

pub open spec fn last_used(metas: Seq<Option<Meta>>, i: int) -> u64 {
    match metas[i] {
        Some(m) => m.last_used,
        None => 0,
    }
}

/// Probe log invariant: distinct, in range, and every probe so far failed.
pub open spec fn log_ok(probed: Seq<int>, n: int, free: Seq<bool>) -> bool {
    &&& probed.no_duplicates()
    &&& forall|k: int| 0 <= k < probed.len() ==> 0 <= #[trigger] probed[k] < n
    &&& forall|k: int| 0 <= k < probed.len() ==> !free[#[trigger] probed[k]]
}

proof fn lemma_log_bounded(probed: Seq<int>, n: int)
    requires
        n >= 0,
        probed.no_duplicates(),
        forall|k: int| 0 <= k < probed.len() ==> 0 <= #[trigger] probed[k] < n,
    ensures
        probed.len() <= n,
{
    probed.unique_seq_to_set();
    let r = vstd::set_lib::set_int_range(0, n);
    vstd::set_lib::lemma_int_range(0, n);
    assert(probed.to_set().subset_of(r)) by {
        assert forall|x: int| probed.to_set().contains(x) implies r.contains(x) by {
            let k = choose|k: int| 0 <= k < probed.len() && probed[k] == x;
        }
    }
    vstd::set_lib::lemma_len_subset(probed.to_set(), r);
}

/// The model of `free(i)`: probe once, record it, count failures as busy.
fn probe(
    i: usize,
    free: &Vec<bool>,
    tried: &mut Vec<bool>,
    busy: &mut usize,
    probed: &mut Ghost<Seq<int>>,
) -> (ok: bool)
    requires
        i < free.len(),
        old(tried).len() == free.len(),
        !old(tried)[i as int],
        log_ok(old(probed)@, free.len() as int, free@),
        forall|j: int| 0 <= j < free.len() ==> (old(tried)[j] <==> old(probed)@.contains(j)),
        *old(busy) == old(probed)@.len(),
    ensures
        ok == free[i as int],
        ok ==> (final(probed)@ == old(probed)@ && *final(tried) == *old(tried) && *final(busy) == *old(busy)),
        !ok ==> final(probed)@ == old(probed)@.push(i as int) && *final(busy) == *old(busy) + 1,
        log_ok(final(probed)@, free.len() as int, free@),
        final(tried).len() == free.len(),
        forall|j: int| 0 <= j < free.len() ==> (final(tried)[j] <==> final(probed)@.contains(j)),
        *final(busy) == final(probed)@.len(),
        final(probed)@.len() <= free.len(),
        !ok ==> final(tried)@ == old(tried)@.update(i as int, true),
{
    if free[i] {
        proof { lemma_log_bounded(probed@, free.len() as int); }
        return true;
    }
    let ghost old_p = probed@;
    proof {
        lemma_log_bounded(old_p, free.len() as int);
    }
    *probed = Ghost(old_p.push(i as int));
    let ghost np = probed@;
    proof {
        assert(!old_p.contains(i as int));
        assert(np.no_duplicates()) by {
            assert forall|x: int, y: int| 0 <= x < np.len() && 0 <= y < np.len() && x != y
                implies np[x] != np[y] by {
                if x == old_p.len() && y < old_p.len() { assert(old_p.contains(np[y])); }
                if y == old_p.len() && x < old_p.len() { assert(old_p.contains(np[x])); }
            }
        }
        assert forall|j: int| 0 <= j < free.len() implies
            (old(tried)[j] || j == i) <==> np.contains(j) by {
            if old_p.contains(j) {
                let k = choose|k: int| 0 <= k < old_p.len() && old_p[k] == j;
                assert(np[k] == j);
            }
            if np.contains(j) && j != i {
                let k = choose|k: int| 0 <= k < np.len() && np[k] == j;
                assert(old_p[k] == j);
            }
            if j == i { assert(np[old_p.len() as int] == j); }
        }
    }
    proof { lemma_log_bounded(np, free.len() as int); }
    tried.set(i, true);
    *busy = *busy + 1;
    false
}

pub fn pick_compatible(
    metas: &Vec<Option<Meta>>,
    me: u64,
    compat: &Vec<bool>,
    same_tc: &Vec<bool>,
    free: &Vec<bool>,
) -> (res: (Option<Pick>, usize))
    requires
        compat.len() == metas.len(),
        same_tc.len() == metas.len(),
        free.len() == metas.len(),
    ensures
        // Soundness: the lease is in range and was actually acquired.
        res.0 matches Some(p) ==> idx(p) < metas.len() && free[idx(p) as int],
        // Completeness: we only give up if every slot was busy.
        res.0 is None ==> forall|j: int| 0 <= j < metas.len() ==> !free[j],
        // `busy` counts distinct failed probes (never double counts a slot).
        res.1 <= metas.len(),
        // Pick kinds mean what they say.
        res.0 matches Some(Pick::Sticky(i)) ==> owned(metas@, me, i as int),
        // The own slot is only reused off-request with the same compiler.
        res.0 matches Some(Pick::Sticky(i)) ==> compat[i as int] || same_tc[i as int],
        res.0 matches Some(Pick::Warm(i)) ==> warm(metas@, compat@, i as int),
        res.0 matches Some(Pick::New(i)) ==> metas[i as int] is None,
        // Priority: a compatible owned slot that is free is always taken.
        forall|j: int| 0 <= j < metas.len() && owned(metas@, me, j)
            && (forall|k: int| 0 <= k < j ==> !owned(metas@, me, k))
            && compat[j] && free[j] ==> res.0 == Some(Pick::Sticky(j as usize)),
        // Never create/reuse a cold tree while a warm one is free.
        (res.0 matches Some(Pick::New(_))) || (res.0 matches Some(Pick::Reused(_))) ==>
            forall|j: int| 0 <= j < metas.len() && warm(metas@, compat@, j) ==> !free[j],
        // Never evict an existing tree while an unused slot number is free.
        res.0 matches Some(Pick::Reused(_)) ==>
            forall|j: int| 0 <= j < metas.len() && metas[j] is None ==> !free[j],
        // Warm picks are the most recently used free warm slot.
        res.0 matches Some(Pick::Warm(i)) ==>
            forall|j: int| 0 <= j < metas.len() && warm(metas@, compat@, j) && free[j]
                ==> last_used(metas@, j) <= last_used(metas@, i as int),
        // Reuse evicts the least recently used free slot.
        res.0 matches Some(Pick::Reused(i)) ==>
            forall|j: int| 0 <= j < metas.len() && free[j]
                ==> last_used(metas@, i as int) <= last_used(metas@, j),
{
    let n = metas.len();
    let mut busy: usize = 0;
    let mut tried: Vec<bool> = Vec::new();
    let mut probed: Ghost<Seq<int>> = Ghost(Seq::empty());
    for k in 0..n
        invariant
            tried.len() == k,
            forall|j: int| 0 <= j < k ==> !tried[j],
    {
        tried.push(false);
    }
    // position() of this session's slot.
    let mut owned_i: Option<usize> = None;
    for k in 0..n
        invariant
            n == metas.len(),
            owned_i matches Some(i) ==> i < k && owned(metas@, me, i as int)
                && forall|j: int| 0 <= j < i ==> !owned(metas@, me, j),
            owned_i is None ==> forall|j: int| 0 <= j < k ==> !owned(metas@, me, j),
    {
        if owned_i.is_none() {
            if let Some(m) = &metas[k] {
                if m.owner == me {
                    owned_i = Some(k);
                }
            }
        }
    }
    proof {
        assert forall|j: int| 0 <= j < n implies (tried[j] <==> probed@.contains(j)) by {}
    }
    // Phase 1: sticky and compatible.
    if let Some(i) = owned_i {
        if compat[i] {
            if probe(i, free, &mut tried, &mut busy, &mut probed) {
                return (Some(Pick::Sticky(i)), busy);
            }
        }
    }
        proof {
        assert(sticky_busy(metas@, me, compat@, free@)) by {
            assert forall|j: int| 0 <= j < metas.len() && owned(metas@, me, j)
                && (forall|k: int| 0 <= k < j ==> !owned(metas@, me, k))
                && compat[j] implies !free[j] by {
                let i = owned_i->Some_0;
                assert(!(i < j) && !(j < i as int));
            }
        }
    }
    // Phase 2: warm candidates, most recently used first.
    loop
        invariant
            n == metas.len() && n == free.len() && n == compat.len() && tried.len() == n,
            log_ok(probed@, n as int, free@),
            forall|j: int| 0 <= j < n ==> (tried[j] <==> probed@.contains(j)),
            busy == probed@.len(),
            sticky_busy(metas@, me, compat@, free@),
            owned_i matches Some(i) ==> i < n && owned(metas@, me, i as int)
                && forall|j: int| 0 <= j < i ==> !owned(metas@, me, j),
            owned_i is None ==> forall|j: int| 0 <= j < n ==> !owned(metas@, me, j),
        ensures
            forall|j: int| 0 <= j < n && warm(metas@, compat@, j) ==> tried[j],
        decreases n - probed@.len(),
    {
        proof { lemma_log_bounded(probed@, n as int); }
        let mut best: Option<usize> = None;
        for k in 0..n
            invariant
                n == metas.len() && n == compat.len() && tried.len() == n,
                best matches Some(b) ==> b < k && !tried[b as int] && warm(metas@, compat@, b as int)
                    && forall|j: int| 0 <= j < k && !tried[j] && warm(metas@, compat@, j)
                        ==> last_used(metas@, j) <= last_used(metas@, b as int),
                best is None ==> forall|j: int| 0 <= j < k ==> tried[j] || !warm(metas@, compat@, j),
        {
            if !tried[k] && compat[k] {
                if let Some(m) = &metas[k] {
                    if m.seeded {
                        let better = match best {
                            None => true,
                            Some(b) => match &metas[b] {
                                Some(mb) => m.last_used > mb.last_used,
                                None => true,
                            },
                        };
                        if better {
                            best = Some(k);
                        }
                    }
                }
            }
        }
        match best {
            None => break,
            Some(b) => {
                let ghost t0 = tried@;
                if probe(b, free, &mut tried, &mut busy, &mut probed) {
                    proof {
                        assert forall|j: int| 0 <= j < n && warm(metas@, compat@, j) && free[j]
                            implies last_used(metas@, j) <= last_used(metas@, b as int) by {
                            if t0[j] {
                                assert(probed@.contains(j));
                                let k = choose|k: int| 0 <= k < probed@.len() && probed@[k] == j;
                            }
                        }
                    }
                    return (Some(Pick::Warm(b)), busy);
                }
            }
        }
        proof { lemma_log_bounded(probed@, n as int); }
    }
    // Here: every warm candidate was probed@ and failed.
    proof {
        assert forall|j: int| 0 <= j < n && warm(metas@, compat@, j) implies !free[j] by {
            assert(probed@.contains(j));
            let k = choose|k: int| 0 <= k < probed@.len() && probed@[k] == j;
        }
    }
    let ghost warm_busy = true;
    // Phase 3: own slot even if not an exact match.
    if let Some(i) = owned_i {
        if !tried[i] && same_tc[i] {
            if probe(i, free, &mut tried, &mut busy, &mut probed) {
                return (Some(Pick::Sticky(i)), busy);
            }
        }
    }
    // Phase 4: unused slot numbers.
    for i in 0..n
        invariant
            n == metas.len() && n == free.len() && n == compat.len() && tried.len() == n,
            log_ok(probed@, n as int, free@),
            forall|j: int| 0 <= j < n ==> (tried[j] <==> probed@.contains(j)),
            busy == probed@.len(),
            sticky_busy(metas@, me, compat@, free@),
            forall|j: int| 0 <= j < n && warm(metas@, compat@, j) ==> !free[j],
            forall|j: int| 0 <= j < i && metas[j] is None ==> tried[j],
    {
        if metas[i].is_none() && !tried[i] {
            if probe(i, free, &mut tried, &mut busy, &mut probed) {
                proof { lemma_log_bounded(probed@, n as int); }
                return (Some(Pick::New(i)), busy);
            }
        }
    }
    proof {
        assert forall|j: int| 0 <= j < n && metas[j] is None implies !free[j] by {
            assert(probed@.contains(j));
            let k = choose|k: int| 0 <= k < probed@.len() && probed@[k] == j;
        }
    }
    // Phase 5: least recently used of the rest.
    loop
        invariant
            n == metas.len() && n == free.len() && n == compat.len() && tried.len() == n,
            log_ok(probed@, n as int, free@),
            forall|j: int| 0 <= j < n ==> (tried[j] <==> probed@.contains(j)),
            busy == probed@.len(),
            sticky_busy(metas@, me, compat@, free@),
            forall|j: int| 0 <= j < n && warm(metas@, compat@, j) ==> !free[j],
            forall|j: int| 0 <= j < n && metas[j] is None ==> !free[j],
        ensures
            forall|j: int| 0 <= j < n ==> tried[j],
        decreases n - probed@.len(),
    {
        proof { lemma_log_bounded(probed@, n as int); }
        let mut best: Option<usize> = None;
        let mut best_t: u64 = 0;
        for k in 0..n
            invariant
                n == metas.len() && tried.len() == n,
                best matches Some(b) ==> b < k && !tried[b as int]
                    && best_t == last_used(metas@, b as int)
                    && forall|j: int| 0 <= j < k && !tried[j]
                        ==> last_used(metas@, b as int) <= last_used(metas@, j),
                best is None ==> forall|j: int| 0 <= j < k ==> tried[j],
        {
            if !tried[k] {
                let t = match &metas[k] {
                    Some(m) => m.last_used,
                    None => 0,
                };
                if best.is_none() || t < best_t {
                    best = Some(k);
                    best_t = t;
                }
            }
        }
        match best {
            None => break,
            Some(b) => {
                let ghost t0 = tried@;
                if probe(b, free, &mut tried, &mut busy, &mut probed) {
                    proof {
                        lemma_log_bounded(probed@, n as int);
                        assert forall|j: int| 0 <= j < n && free[j]
                            implies last_used(metas@, b as int) <= last_used(metas@, j) by {
                            if t0[j] {
                                assert(probed@.contains(j));
                                let k = choose|k: int| 0 <= k < probed@.len() && probed@[k] == j;
                            }
                        }
                    }
                    return (Some(Pick::Reused(b)), busy);
                }
            }
        }
        proof { lemma_log_bounded(probed@, n as int); }
    }
    proof {
        lemma_log_bounded(probed@, n as int);
        assert forall|j: int| 0 <= j < n implies !free[j] by {
            assert(probed@.contains(j));
            let k = choose|k: int| 0 <= k < probed@.len() && probed@[k] == j;
        }
    }
    (None, busy)
}

} // verus!
