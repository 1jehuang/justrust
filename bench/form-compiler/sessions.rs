//! Identical full source strings in both modes, with no precomputed deltas,
//! scans, retained sources, symbol IDs or native images passed into the timer.
use super::{Change, FilePilot, workload};

#[derive(Debug, Clone, Copy)]
enum Outcome {
    Run(u32),
    Check,
    Missing,
}

struct Request {
    source: String,
    outcome: Outcome,
}

// The compiler receives source bytes, not the generator's array of items.
// Mixed: start, check only, fail, recover with shuffled declarations, delete
// and redirect a caller, then restore the old name. Both modes must respond
// to every request. The clean session gets exactly the same capacity limit.
fn sources(n: usize, steps: usize, change: Option<Change>) -> Vec<Request> {
    workload(n, steps, change.unwrap_or(Change::Body))
        .into_iter()
        .enumerate()
        .map(|(i, mut rev)| {
            let mut outcome = Outcome::Run(rev.answer);
            if change.is_none() {
                match i {
                    1 => outcome = Outcome::Check,
                    2 => {
                        rev.items[0] = "fn f0(x:u32)->u32{lost_1(x)}".into();
                        outcome = Outcome::Missing;
                    }
                    3 => rev.items.reverse(),
                    4 => {
                        rev.items[2] = "fn f2(x:u32)->u32{f0(x)-f0(x)}".into();
                        rev.items.remove(1);
                        outcome = Outcome::Run((n - 1) as u32);
                    }
                    _ => {}
                }
            }
            Request {
                source: rev.items.join("\n"),
                outcome,
            }
        })
        .collect()
}

fn timed(n: usize, entry: &str, requests: &[Request], fresh: bool) -> (u128, [u64; 3]) {
    let start = std::time::Instant::now();
    let mut session = None;
    let mut work = [0; 3];
    for request in requests {
        let file = session.get_or_insert_with(|| FilePilot::new(n));
        let base = file.p.generation();
        let code = file.check(&request.source);
        match request.outcome {
            Outcome::Missing => {
                assert_eq!(code, 6);
                assert_eq!(file.p.generation(), base);
                assert!(!file.p.available(base, 0));
            }
            Outcome::Check => {
                assert_eq!(code, 0);
                assert!(!file.p.available(base + 1, 0));
            }
            Outcome::Run(expected) => {
                assert_eq!(code, 0, "diagnostic at {:?}", file.p.error());
                file.build();
                assert_eq!(file.run(entry, 41), expected);
            }
        }
        work[0] += file.p.checked();
        work[1] += file.p.shaped();
        work[2] += file.p.emitted();
        if fresh {
            drop(session.take());
        }
    }
    drop(session);
    (start.elapsed().as_nanos(), work)
}

// Fail on semantic work regressions. Wall-clock noise is reported, not used
// as a correctness test. Count rejected work, tombstones and coalescing too.
fn counts(n: u64, steps: u64, change: Option<Change>) -> [[u64; 3]; 2] {
    let full = n * steps;
    let extra = steps - 1;
    let resident = match change {
        Some(Change::Body) => [n + 2 * extra, n, n + 2 * extra],
        Some(Change::Edge | Change::Retarget) => [n + extra, n + (n - 2) * extra, n + extra],
        Some(Change::Dense) => [full, n, full],
        None => {
            assert_eq!(steps, 6);
            return [
                [6 * n - 1, 5 * n - 1, 4 * n - 1],
                [n + 12, 3 * n - 2, n + 8],
            ];
        }
    };
    [[full; 3], resident]
}

#[test]
fn full_source_replay_including_errors_and_check_to_build() {
    for change in [
        Some(Change::Body),
        Some(Change::Retarget),
        Some(Change::Dense),
        None,
    ] {
        let requests = sources(32, 6, change);
        let expected = counts(32, 6, change);
        for (i, fresh) in [true, false].into_iter().enumerate() {
            assert_eq!(
                timed(32, "f31", &requests, fresh).1,
                expected[i],
                "{change:?} fresh={fresh}"
            );
        }
    }
}

#[test]
#[ignore = "run with run.py --measure"]
fn whole_file_comparison() {
    const PAIRS: usize = 36;
    for (n, steps, change) in [
        (4096, 1, Some(Change::Body)),
        (16, 6, Some(Change::Body)),
        (4096, 2, Some(Change::Body)),
        (4096, 6, Some(Change::Body)),
        (4096, 16, Some(Change::Body)),
        (4096, 6, Some(Change::Retarget)),
        (4096, 6, Some(Change::Dense)),
        (4096, 6, None),
    ] {
        let requests = sources(n, steps, change);
        let entry = format!("f{}", n - 1);
        let expected = counts(n as u64, steps as u64, change);
        let mut samples = [[0u128; PAIRS]; 2];
        for i in 0..PAIRS {
            for mode in [i % 2, 1 - i % 2] {
                let (ns, work) = timed(n, &entry, &requests, mode == 0);
                assert_eq!(work, expected[mode]);
                samples[mode][i] = ns;
            }
        }
        let wins = samples[1]
            .iter()
            .zip(samples[0])
            .filter(|(r, f)| **r < *f)
            .count();
        let stats = samples.map(|mut a| {
            a.sort_unstable();
            [
                (a[PAIRS / 2 - 1] + a[PAIRS / 2]) / 2,
                a[(95 * PAIRS).div_ceil(100) - 1],
                a.iter().sum::<u128>(),
            ]
        });
        let bytes: usize = requests.iter().map(|r| r.source.len()).sum();
        let kind = change.map_or("Mixed".into(), |kind| format!("{kind:?}"));
        println!(
            "file n={n} steps={steps} {kind} bytes={bytes} fresh/resident [median,p95,sum] ns {stats:?} work={expected:?} wins={wins}/{PAIRS}"
        );
    }
}
