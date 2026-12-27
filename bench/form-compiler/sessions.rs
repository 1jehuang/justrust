//! Identical full source strings in all three modes, with no precomputed deltas,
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
// and redirect a caller, then restore the old name. All modes must respond
// to every request. The clean session gets exactly the same capacity limit.
fn sources(n: usize, steps: usize, change: Option<Change>) -> Vec<Request> {
    workload(n, steps, change.unwrap_or(Change::Body))
        .into_iter()
        .enumerate()
        .map(|(i, mut rev)| {
            let mut outcome = Outcome::Run(rev.answer);
            if change == Some(Change::Spread) {
                // Deliberately defeat the contiguous-window optimization.
                rev.items.swap(1, n - 1);
            }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    Fresh,
    Rescan,
    Window,
}
const MODES: [Path; 3] = [Path::Fresh, Path::Rescan, Path::Window];

fn timed(n: usize, entry: &str, requests: &[Request], mode: Path) -> (u128, [u64; 3], u64) {
    let start = std::time::Instant::now();
    let mut session = None;
    let mut work = [0; 3];
    let mut carried = 0;
    for request in requests {
        let file = session.get_or_insert_with(|| FilePilot::new(n));
        let base = file.p.generation();
        let code = if mode == Path::Rescan {
            file.rescan(&request.source)
        } else {
            file.check(&request.source)
        };
        carried += file.carried_bytes();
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
        if mode == Path::Fresh {
            drop(session.take());
        }
    }
    drop(session);
    (start.elapsed().as_nanos(), work, carried)
}

// Fail on semantic work regressions. Wall-clock noise is reported, not used
// as a correctness test. Count rejected work, tombstones and coalescing too.
fn counts(n: u64, steps: u64, change: Option<Change>) -> [[u64; 3]; 2] {
    let full = n * steps;
    let extra = steps - 1;
    let resident = match change {
        Some(Change::Body | Change::Spread) => [n + 2 * extra, n, n + 2 * extra],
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
        Some(Change::Spread),
        Some(Change::Retarget),
        Some(Change::Dense),
        None,
    ] {
        let requests = sources(32, 6, change);
        let expected = counts(32, 6, change);
        for mode in MODES {
            let (_, work, carried) = timed(32, "f31", &requests, mode);
            assert_eq!(
                work,
                expected[usize::from(mode != Path::Fresh)],
                "{change:?} {mode:?}"
            );
            if mode != Path::Window || change == Some(Change::Spread) {
                assert_eq!(carried, 0);
            } else if change == Some(Change::Body) {
                assert!(carried > 0);
            }
        }
    }
}

#[test]
#[ignore = "run with run.py --measure"]
fn whole_file_comparison() {
    const TRIALS: usize = 36;
    let orders = [
        [0, 1, 2],
        [2, 1, 0],
        [1, 2, 0],
        [0, 2, 1],
        [2, 0, 1],
        [1, 0, 2],
    ];
    for (n, steps, change) in [
        (4096, 1, Some(Change::Body)),
        (16, 6, Some(Change::Body)),
        (4096, 2, Some(Change::Body)),
        (4096, 6, Some(Change::Body)),
        (4096, 16, Some(Change::Body)),
        (4096, 6, Some(Change::Spread)),
        (4096, 6, Some(Change::Retarget)),
        (4096, 6, Some(Change::Dense)),
        (4096, 6, None),
    ] {
        let requests = sources(n, steps, change);
        let entry = format!("f{}", n - 1);
        let expected = counts(n as u64, steps as u64, change);
        let mut samples = [[0u128; TRIALS]; 3];
        let mut carried = [0; 3];
        for i in 0..TRIALS {
            for mode in orders[i % orders.len()] {
                let (ns, work, bytes) = timed(n, &entry, &requests, MODES[mode]);
                assert_eq!(work, expected[mode.min(1)]);
                samples[mode][i] = ns;
                if i == 0 {
                    carried[mode] = bytes;
                }
                assert_eq!(carried[mode], bytes);
            }
        }
        assert_eq!(&carried[..2], &[0, 0]);
        let wins = [0, 1].map(|j| {
            samples[2]
                .iter()
                .zip(samples[j])
                .filter(|(r, f)| **r < *f)
                .count()
        });
        let stats = samples.map(|mut a| {
            a.sort_unstable();
            [
                (a[TRIALS / 2 - 1] + a[TRIALS / 2]) / 2,
                a[(95 * TRIALS).div_ceil(100) - 1],
                a.iter().sum::<u128>(),
            ]
        });
        let bytes: usize = requests.iter().map(|r| r.source.len()).sum();
        let kind = change.map_or("Mixed".into(), |kind| format!("{kind:?}"));
        println!(
            "file n={n} steps={steps} {kind} bytes={bytes} fresh/rescan/window [median,p95,sum] ns {stats:?} work={expected:?} carried={} wins={wins:?}/{TRIALS}",
            carried[2]
        );
    }
}
