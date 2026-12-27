//! Libtest starts the filtered tests in harness order, even if `--exact`
//! names arrive in another order. A late long test can set the wall without
//! accounting for much of the *sum* of all concurrently running tests.

use super::{Request, SLOW_TEST_SECS, Selection};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::time::Duration;

/// Only consider ordinary recorded runs. Keep explicit controls and output
/// modes, ignored-test selection, and caller-provided exact lists unchanged.
pub(super) fn eligible(req: &Request, selection: &Selection<'_>) -> bool {
    selection.exact_count().is_none()
        && selection.base == ["-Z", "unstable-options", "--report-time"]
        && !req.env.iter().any(|(k, _)| k == "JUSTRUST_TEST_JOBS")
}

/// Estimate the start of each selected test under libtest's default FIFO
/// dispatch. Unknown/fast tests contribute zero wait. Never turn a history
/// entry into a test name: both groups come from this invocation's listing.
pub(super) fn advance<'a>(
    names: &'a [String],
    durations: &HashMap<String, f64>,
    threads: usize,
) -> Option<Vec<Vec<&'a str>>> {
    // At most one extra runnable test per sixteen hardware threads, and at
    // most two in all. One side process, not another full suite's fan-out.
    let cap = (threads / 16).min(2);
    if cap == 0 || names.len() <= threads || !names.is_sorted() {
        return None;
    }
    let mut free = BinaryHeap::from(vec![Reverse(Duration::ZERO); threads]);
    let mut wall = Duration::ZERO;
    let mut known = 0;
    let mut timing = Vec::with_capacity(names.len());
    for name in names {
        let cost = match durations.get(name) {
            Some(&secs) => {
                known += 1;
                Duration::try_from_secs_f64(secs).ok()?
            }
            None => Duration::ZERO,
        };
        let mut slot = free.peek_mut()?;
        let end = slot.0.checked_add(cost)?;
        *slot = Reverse(end);
        wall = wall.max(end);
        timing.push((cost, end));
    }
    if known < names.len().div_ceil(2) || known <= threads {
        return None;
    }

    // Insist on both 250 ms and 10% predicted savings. Every test ending
    // after the target must fit it if launched immediately. Removing those
    // names from the FIFO cannot delay the others in this queue model.
    let target = wall.checked_sub((wall / 10).max(Duration::from_millis(250)))?;
    let long = Duration::from_secs_f64(SLOW_TEST_SECS).max(wall / 3);
    let mut early = Vec::new();
    let mut rest = Vec::new();
    for (name, (cost, end)) in names.iter().zip(timing) {
        if end <= target {
            rest.push(name.as_str());
        } else if cost >= long && cost <= target && early.len() < cap {
            early.push(name.as_str());
        } else {
            return None;
        }
    }
    Some(vec![early, rest])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(short: usize, long: usize) -> (Vec<String>, HashMap<String, f64>) {
        let mut names = Vec::new();
        let mut durations = HashMap::new();
        for i in 0..short + long {
            let name = format!("selected::t_{i:04}");
            durations.insert(name.clone(), if i < short { 0.3 } else { 1.5 });
            names.push(name);
        }
        (names, durations)
    }

    #[test]
    fn advance_the_critical_tail_not_the_largest_fraction_of_summed_time() {
        let (names, mut durations) = fixture(288, 2);
        // History from earlier filters must not influence the decision or
        // introduce an unselected name into either exact command.
        durations.insert("unrelated::long".into(), 600.0);
        let groups = advance(&names, &durations, 96).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], ["selected::t_0288", "selected::t_0289"]);
        assert_eq!(groups[1], names[..288]);
        let mut actual = groups.concat();
        actual.sort_unstable();
        assert_eq!(actual, names);
    }

    #[test]
    fn avoid_unprofitable_sparse_and_oversubscribed_plans() {
        for (short, long, threads) in [
            (96, 2, 128),
            (288, 3, 96),
            (16, 1, 8),
            (32, 2, 16),
            (288, 0, 96),
        ] {
            let (names, durations) = fixture(short, long);
            assert!(advance(&names, &durations, threads).is_none());
        }
        let (mut names, mut durations) = fixture(288, 1);
        assert!(advance(&names, &durations, 96).is_some());
        names.reverse();
        assert!(advance(&names, &durations, 96).is_none());
        names.reverse();
        // Longest test starts in the first wave already.
        durations.insert(names[0].clone(), 4.0);
        assert!(advance(&names, &durations, 96).is_none());
        // One full wave has history but most selected tests do not.
        for name in &names[..160] {
            durations.remove(name);
        }
        assert!(advance(&names, &durations, 96).is_none());
    }

    #[test]
    fn no_new_group_for_explicit_job_limits_or_custom_harness_arguments() {
        let mut req = Request {
            bin: "test".into(),
            cwd: ".".into(),
            args: [
                "-Z",
                "unstable-options",
                "--report-time",
                "selected::",
                "--skip",
                "excluded",
            ]
            .map(str::to_owned)
            .to_vec(),
            env: Vec::new(),
        };
        let can_advance = |req: &Request| eligible(req, &Selection::parse(&req.args).unwrap());
        assert!(can_advance(&req));
        for flag in [
            "--ignored",
            "--include-ignored",
            "--show-output",
            "--quiet",
            "--exact",
            "--test-threads=96",
        ] {
            req.args.push(flag.into());
            assert!(!can_advance(&req), "{flag}");
            req.args.pop();
        }
        req.env.push(("JUSTRUST_TEST_JOBS".into(), "1".into()));
        assert!(!can_advance(&req));
    }
}
