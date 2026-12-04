//! Verified model of `remote_evict::plan` (src/remote_evict.rs): which
//! mirrored target dirs on a hosted build disk to delete to free `need`
//! bytes. Deleting the wrong tree kills a live build or a warm cache.
//!
//! Model: each registry root is a record of oracle answers (`target_of`
//! ok, `in_use_by_other`, `size`). Production groups by `last_build_end`
//! (BTreeMap, ascending), sorts each group by size descending with a stable
//! sort over path order; here that is selection by the same total key
//! (last_build_end asc, bytes desc, registry index asc).
use vstd::prelude::*;

verus! {

pub struct Root {
    pub leases: u64,
    pub last_build_end: u64,
    pub target_ok: bool,
    pub in_use: bool,
    pub bytes: u64,
}

pub open spec fn sat_add(a: u64, b: u64) -> u64 {
    if a + b > u64::MAX { u64::MAX } else { (a + b) as u64 }
}

pub open spec fn eligible(r: Root, now: u64, grace: u64) -> bool {
    &&& r.leases == 0
    &&& sat_add(r.last_build_end, grace) <= now
    &&& r.target_ok
    &&& !r.in_use
}

/// Eviction order: oldest build first, then largest, then registry order.
pub open spec fn before(rs: Seq<Root>, a: int, b: int) -> bool {
    rs[a].last_build_end < rs[b].last_build_end
    || (rs[a].last_build_end == rs[b].last_build_end && rs[a].bytes > rs[b].bytes)
    || (rs[a].last_build_end == rs[b].last_build_end && rs[a].bytes == rs[b].bytes && a <= b)
}

pub fn plan(roots: &Vec<Root>, need: u64, grace: u64, now: u64)
    -> (res: (Vec<usize>, Ghost<Seq<u64>>))
    ensures
        res.1@.len() == res.0.len(),
        // Never evict a leased, recent, unsafe or in-use root.
        forall|k: int| 0 <= k < res.0.len() ==> res.0[k] < roots.len()
                    && eligible(roots@[res.0[k] as int], now, grace),
        res.0@.no_duplicates(),
        // Coverage: we fall short of `need` only when nothing is left.
        (if res.0.len() == 0 { 0 } else { res.1@.last() }) < need ==> forall|i: int| 0 <= i < roots.len()
                    && eligible(roots@[i], now, grace) ==> res.0@.contains(i as usize),
        // Minimality: every eviction but the last was still needed.
        forall|k: int| 0 <= k < res.0.len() - 1 ==> res.1@[k] < need,
        need == 0 ==> res.0.len() == 0,
        // Order: evictions are sorted and precede every spared candidate.
        forall|a: int, b: int| 0 <= a < b < res.0.len()
                    ==> before(roots@, res.0[a] as int, res.0[b] as int),
        forall|k: int, i: int| 0 <= k < res.0.len() && 0 <= i < roots.len()
                    && eligible(roots@[i], now, grace) && !res.0@.contains(i as usize)
                    ==> before(roots@, res.0[k] as int, i),
{
    let n = roots.len();
    let mut chosen: Vec<usize> = Vec::new();
    let mut taken: Vec<bool> = Vec::new();
    for k in 0..n
        invariant taken.len() == k, forall|j: int| 0 <= j < k ==> !taken[j],
    {
        taken.push(false);
    }
    let mut freed: u64 = 0;
    let mut log: Ghost<Seq<u64>> = Ghost(Seq::empty());
    while freed < need
        invariant
            n == roots.len(), taken.len() == n,
            log@.len() == chosen.len(),
            chosen.len() > 0 ==> log@.last() == freed,
            chosen.len() == 0 ==> freed == 0,
            need == 0 ==> chosen.len() == 0,
            forall|k: int| 0 <= k < chosen.len() - 1 ==> log@[k] < need,
            chosen.len() > 0 ==> log@[chosen.len() - 1] == freed,
            forall|j: int| 0 <= j < n ==> (taken[j] <==> chosen@.contains(j as usize)),
            forall|k: int| 0 <= k < chosen.len() ==> chosen[k] < n
                && eligible(roots@[chosen[k] as int], now, grace),
            chosen@.no_duplicates(),
            forall|a: int, b: int| 0 <= a < b < chosen.len()
                ==> before(roots@, chosen[a] as int, chosen[b] as int),
            forall|k: int, i: int| 0 <= k < chosen.len() && 0 <= i < n
                && eligible(roots@[i], now, grace) && !taken[i]
                ==> before(roots@, chosen[k] as int, i),
        ensures
            n == roots.len(), taken.len() == n,
            log@.len() == chosen.len(),
            chosen.len() > 0 ==> log@.last() == freed,
            chosen.len() == 0 ==> freed == 0,
            need == 0 ==> chosen.len() == 0,
            forall|k: int| 0 <= k < chosen.len() - 1 ==> log@[k] < need,
            forall|j: int| 0 <= j < n ==> (taken[j] <==> chosen@.contains(j as usize)),
            forall|k: int| 0 <= k < chosen.len() ==> chosen[k] < n
                && eligible(roots@[chosen[k] as int], now, grace),
            chosen@.no_duplicates(),
            forall|a: int, b: int| 0 <= a < b < chosen.len()
                ==> before(roots@, chosen[a] as int, chosen[b] as int),
            forall|k: int, i: int| 0 <= k < chosen.len() && 0 <= i < n
                && eligible(roots@[i], now, grace) && !taken[i]
                ==> before(roots@, chosen[k] as int, i),
            freed < need ==> forall|i: int| 0 <= i < n && eligible(roots@[i], now, grace) ==> taken[i],
        decreases n - chosen.len(),
    {
        proof { lemma_bound(chosen@, n); }
        let mut best: Option<usize> = None;
        for i in 0..n
            invariant
                n == roots.len(), taken.len() == n,
                best matches Some(b) ==> b < i && !taken[b as int] && eligible(roots@[b as int], now, grace)
                    && forall|j: int| 0 <= j < i && !taken[j] && eligible(roots@[j], now, grace)
                        ==> before(roots@, b as int, j),
                best is None ==> forall|j: int| 0 <= j < i ==> taken[j] || !eligible(roots@[j], now, grace),
        {
            let r = &roots[i];
            let end = r.last_build_end.saturating_add(grace);
            if !taken[i] && r.leases == 0 && end <= now && r.target_ok && !r.in_use {
                let better = match best {
                    None => true,
                    Some(b) => {
                        let rb = &roots[b];
                        r.last_build_end < rb.last_build_end
                            || (r.last_build_end == rb.last_build_end && r.bytes > rb.bytes)
                    }
                };
                if better {
                    best = Some(i);
                }
            }
        }
        match best {
            None => break,
            Some(b) => {
                let ghost old_c = chosen@;
                proof {
                    assert(!old_c.contains(b)) by {
                        if old_c.contains(b) {
                            let k = choose|k: int| 0 <= k < old_c.len() && old_c[k] == b;
                        }
                    }
                }
                taken.set(b, true);
                chosen.push(b);
                freed = freed.saturating_add(roots[b].bytes);
                log = Ghost(log@.push(freed));
                proof {
                    assert forall|j: int| 0 <= j < n implies (taken[j] <==> chosen@.contains(j as usize)) by {
                        if old_c.contains(j as usize) {
                            let k = choose|k: int| 0 <= k < old_c.len() && old_c[k] == j as usize;
                            assert(chosen@[k] == j as usize);
                        }
                        if chosen@.contains(j as usize) && j != b {
                            let k = choose|k: int| 0 <= k < chosen@.len() && chosen@[k] == j as usize;
                            assert(k < old_c.len());
                            assert(old_c[k] == j as usize);
                        }
                        if j == b { assert(chosen@[old_c.len() as int] == b); }
                    }
                    assert(chosen@.no_duplicates()) by {
                        assert forall|x: int, y: int| 0 <= x < chosen@.len() && 0 <= y < chosen@.len() && x != y
                            implies chosen@[x] != chosen@[y] by {
                            if x == old_c.len() && y < old_c.len() { assert(old_c.contains(chosen@[y])); }
                            if y == old_c.len() && x < old_c.len() { assert(old_c.contains(chosen@[x])); }
                        }
                    }
                }
            }
        }
        proof { lemma_bound(chosen@, n); }
    }
    proof {
        if (if chosen.len() == 0 { 0 } else { log@.last() }) < need {
            assert forall|i: int| 0 <= i < roots.len() && eligible(roots@[i], now, grace)
                implies chosen@.contains(i as usize) by {
                assert(taken[i]);
            }
        }
    }
    (chosen, log)
}

proof fn lemma_bound(s: Seq<usize>, n: usize)
    requires s.no_duplicates(), forall|k: int| 0 <= k < s.len() ==> s[k] < n,
    ensures s.len() <= n,
{
    let t = s.map_values(|x: usize| x as int);
    assert(t.no_duplicates()) by {
        assert forall|x: int, y: int| 0 <= x < t.len() && 0 <= y < t.len() && x != y implies t[x] != t[y] by {
            assert(s[x] != s[y]);
        }
    }
    t.unique_seq_to_set();
    let r = vstd::set_lib::set_int_range(0, n as int);
    vstd::set_lib::lemma_int_range(0, n as int);
    assert(t.to_set().subset_of(r)) by {
        assert forall|x: int| t.to_set().contains(x) implies r.contains(x) by {
            let k = choose|k: int| 0 <= k < t.len() && t[k] == x;
        }
    }
    vstd::set_lib::lemma_len_subset(t.to_set(), r);
}

} // verus!
