//! Verified models of `slots::artifact_hash` and `slots::dir_hash`
//! (src/slots.rs). Slot refresh uses them to match build units between the
//! shared target and a slot; a wrong hash marks the wrong unit stale.
//! Strings are modelled as their UTF-8 bytes; results are byte offsets of
//! the hash (production returns the `&str` slice at that offset).
use vstd::prelude::*;

verus! {

pub open spec fn is_lhex(c: u8) -> bool {
    (48 <= c <= 57) || (97 <= c <= 102)
}

pub open spec fn is_hex(c: u8) -> bool {
    is_lhex(c) || (65 <= c <= 70)
}

/// `-` followed by 16 lowercase hex digits, then `.` or the end.
pub open spec fn hash_at(b: Seq<u8>, i: int) -> bool {
    &&& 0 <= i && i + 17 <= b.len()
    &&& b[i] == 45u8
    &&& forall|k: int| i + 1 <= k < i + 17 ==> is_lhex(#[trigger] b[k])
    &&& (i + 17 == b.len() || b[i + 17] == 46u8)
}

fn lhex(c: u8) -> (r: bool)
    ensures r == is_lhex(c),
{
    (48 <= c && c <= 57) || (97 <= c && c <= 102)
}

/// Returns the offset of the dash before the first valid unit hash.
pub fn artifact_hash(b: &Vec<u8>) -> (r: Option<usize>)
    ensures
        r matches Some(i) ==> hash_at(b@, i as int)
            && forall|j: int| 0 <= j < i ==> !hash_at(b@, j),
        r is None ==> forall|j: int| 0 <= j < b.len() ==> !hash_at(b@, j),
{
    let n = b.len();
    let mut i: usize = 0;
    while i < n
        invariant
            n == b.len(),
            forall|j: int| 0 <= j < i ==> !hash_at(b@, j),
        decreases n - i,
    {
        if b[i] == 45 && n >= 17 && i <= n - 17 {
            let mut ok = true;
            let mut k: usize = i + 1;
            while k < i + 17
                invariant
                    n == b.len(), i + 17 <= n, i + 1 <= k <= i + 17,
                    ok <==> forall|m: int| i + 1 <= m < k ==> is_lhex(#[trigger] b[m]),
                decreases i + 17 - k,
            {
                if !lhex(b[k]) {
                    ok = false;
                }
                k += 1;
            }
            if ok && (i + 17 == n || b[i + 17] == 46) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

pub open spec fn no_dash_from(b: Seq<u8>, p: int) -> bool {
    forall|k: int| p <= k < b.len() ==> b[k] != 45u8
}

/// `rsplit_once('-')` then exactly 16 hex digits (either case).
pub fn dir_hash(b: &Vec<u8>) -> (r: Option<usize>)
    ensures
        r matches Some(p) ==> b[p as int] == 45u8 && no_dash_from(b@, p + 1)
            && p + 17 == b.len()
            && forall|k: int| p + 1 <= k < b.len() ==> is_hex(#[trigger] b[k]),
        r is None ==> no_dash_from(b@, 0) || exists|p: int| 0 <= p < b.len()
            && b[p] == 45u8 && no_dash_from(b@, p + 1)
            && !(p + 17 == b.len() && forall|k: int| p + 1 <= k < b.len() ==> is_hex(#[trigger] b[k])),
{
    let n = b.len();
    let mut p = n;
    while p > 0
        invariant
            n == b.len(), p <= n, no_dash_from(b@, p as int),
        ensures
            n == b.len(), p <= n, no_dash_from(b@, p as int),
            p == 0 || b[p - 1] == 45u8,
        decreases p,
    {
        if b[p - 1] == 45 {
            break;
        }
        p -= 1;
    }
    if p == 0 {
        return None;
    }
    let d = p - 1;
    if n - p != 16 {
        assert(!(d + 17 == n));
        return None;
    }
    let mut k = p;
    while k < n
        invariant
            n == b.len(), p <= k <= n, d + 1 == p, n - p == 16,
            b[d as int] == 45u8, no_dash_from(b@, p as int),
            forall|m: int| p <= m < k ==> is_hex(#[trigger] b[m]),
        decreases n - k,
    {
        let c = b[k];
        if !(lhex(c) || (65 <= c && c <= 70)) {
            assert(!is_hex(b[k as int]));
            return None;
        }
        k += 1;
    }
    Some(d)
}

} // verus!
