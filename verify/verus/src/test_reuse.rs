//! Verified model of `test_reuse::reusable` (src/test_reuse.rs), the gate
//! that skips a test run by replaying a stored result. Skipping is only
//! sound when nothing the tests depend on changed. Proven: a result is
//! replayed only if it passed, was recorded for the identical tree key, and
//! its age is in `[0, MAX_AGE]`. The lower bound is the bug this proof
//! found: production accepted any negative age, so after the clock stepped
//! back a result stayed reusable until the clock caught up.
//!
//! Model: f64 seconds become i64 (NaN is handled by `RangeInclusive::contains`
//! returning false in production, covered by a unit test); the tree key is
//! an opaque u64 (`Option<String>` -> 0 means None).
use vstd::prelude::*;

verus! {

pub const MAX_AGE: i64 = 12 * 3600;

pub struct Entry { pub passed: bool, pub tree: u64, pub at: i64 }

pub fn reusable(e: &Entry, tree: u64, now: i64) -> (r: bool)
    requires tree != 0, -1_000_000_000_000 <= now <= 1_000_000_000_000,
        -1_000_000_000_000 <= e.at <= 1_000_000_000_000,
    ensures r ==> e.passed && e.tree == tree && e.at <= now && now - e.at <= MAX_AGE,
        (e.passed && e.tree == tree && e.at <= now && now - e.at <= MAX_AGE) ==> r,
{
    let age = now - e.at;
    e.passed && e.tree == tree && 0 <= age && age <= MAX_AGE
}

} // verus!
