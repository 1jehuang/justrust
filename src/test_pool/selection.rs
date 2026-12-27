//! Splits only change the grouping of tests. Never infer a selection from
//! history: use the current binary's own complete, filtered discovery list.

use super::Request;
use std::collections::HashSet;

/// Preserve the harness's own thread budget and ordering when requested.
pub(super) fn controlled(req: &Request) -> bool {
    req.env.iter().any(|(key, _)| {
        matches!(
            key.as_str(),
            "RUST_TEST_THREADS"
                | "RUST_TEST_SHUFFLE"
                | "RUST_TEST_SHUFFLE_SEED"
                | "RUST_TEST_NOCAPTURE"
        )
    }) || req.args.iter().any(|a| {
        matches!(
            a.split('=').next(),
            Some("--test-threads" | "--shuffle" | "--shuffle-seed" | "--fail-fast")
        )
    })
}

/// Parse once so discovery and exact execution agree on which arguments are
/// selectors. The original argv remains untouched for the whole-binary path.
#[derive(Default)]
pub(super) struct Selection<'a> {
    pub base: Vec<String>,
    pub list: Vec<&'a str>,
    filters: Vec<&'a str>,
    skips: Vec<&'a str>,
    exact: bool,
}

impl<'a> Selection<'a> {
    pub fn parse(args: &'a [String]) -> Option<Self> {
        let mut s = Self::default();
        s.list.push("--list");
        let mut words = args.iter().map(String::as_str);
        while let Some(a) = words.next() {
            match a {
                "--skip" => {
                    let value = words.next()?;
                    s.list.extend([a, value]);
                    s.skips.push(value);
                }
                _ if a.starts_with("--skip=") => {
                    s.list.push(a);
                    s.skips.push(a.strip_prefix("--skip=")?);
                }
                "--exact" => {
                    s.list.push(a);
                    s.exact = true;
                }
                "--ignored" | "--include-ignored" => {
                    s.list.push(a);
                    s.base.push(a.to_owned());
                }
                "-q" | "--quiet" | "--show-output" | "--report-time" | "--ensure-time"
                | "--test" => {
                    s.base.push(a.to_owned());
                }
                _ if matches!(
                    a.split('=').next(),
                    Some(
                        "--test-threads"
                            | "--color"
                            | "--format"
                            | "-Z"
                            | "--logfile"
                            | "--shuffle-seed"
                    )
                ) =>
                {
                    s.base.push(a.to_owned());
                    if !a.contains('=') {
                        s.base.push(words.next()?.to_owned());
                    }
                }
                _ if a.starts_with('-') => return None,
                _ => {
                    s.list.push(a);
                    s.filters.push(a);
                }
            }
        }
        Some(s)
    }

    pub fn exact_count(&self) -> Option<usize> {
        self.exact.then_some(self.filters.len())
    }

    /// Only used to rule out stale history and reject contradictory listings,
    /// never to select tests for execution. Libtest handles ignored tests.
    pub fn matches(&self, name: &str) -> bool {
        let matches = |filter: &&str| {
            if self.exact {
                name == *filter
            } else {
                name.contains(*filter)
            }
        };
        (self.filters.is_empty() || self.filters.iter().any(matches))
            && !self.skips.iter().any(matches)
    }

    pub fn names(&self, stdout: &[u8]) -> Option<Vec<String>> {
        let mut lines = std::str::from_utf8(stdout).ok()?.lines();
        let n: usize = lines
            .next_back()?
            .strip_suffix(" tests, 0 benchmarks")?
            .parse()
            .ok()?;
        // A benchmark would also run once as a test. Reject mixed listings,
        // truncated output, duplicate names and names that could become flags.
        if n < 2 || !lines.next_back()?.is_empty() {
            return None;
        }
        let mut seen = HashSet::new();
        let mut names = Vec::new();
        for line in lines {
            let name = line.strip_suffix(": test")?;
            if name.is_empty()
                || name.starts_with('-')
                || name.trim() != name
                || name.chars().any(char::is_control)
                || !self.matches(name)
                || !seen.insert(name)
            {
                return None;
            }
            names.push(name.to_owned());
        }
        (names.len() == n).then_some(names)
    }
}

/// A valid original command may exceed exec limits when expanded into exact
/// names. Budget *all* groups before launching any, including pointer storage,
/// the complete inherited environment and headroom for the platform runtime.
pub(super) fn fits(req: &Request, args: &[String]) -> bool {
    #[cfg(unix)]
    let limit = {
        // SAFETY: sysconf only reads the current process's argument limit.
        let bytes = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
        usize::try_from(bytes)
            .unwrap_or(128 * 1024)
            .saturating_sub(16 * 1024)
    };
    // Windows quotes a UTF-16 command line of at most 32,767 code units.
    #[cfg(not(unix))]
    let limit = 15 * 1024;
    fits_with_limit(req, args, limit)
}

fn fits_with_limit(req: &Request, args: &[String], limit: usize) -> bool {
    let size = |n: usize| n + 1 + size_of::<usize>();
    let env = req
        .env
        .iter()
        .map(|(k, v)| size(k.len() + 1 + v.len()))
        .sum::<usize>();
    let argv = args.iter().map(|a| size(a.len())).sum::<usize>();
    // Linux also limits individual arguments to 32 pages.
    args.iter().all(|a| a.len() < 128 * 1024) && size(req.bin.len()) + env + argv <= limit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: &[&str]) -> Request {
        Request {
            bin: "test-run".into(),
            cwd: ".".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: Vec::new(),
        }
    }

    #[test]
    fn keep_explicit_order_and_thread_budgets_whole() {
        for args in [
            &["--test-threads", "2"][..],
            &["--test-threads=20"],
            &["--shuffle"],
            &["--shuffle-seed=22"],
            &["--shuffle-seed", "6"],
            &["--fail-fast"],
        ] {
            assert!(controlled(&request(args)), "{args:?}");
        }
        let mut req = request(&["-Z", "unstable-options", "--report-time", "worker"]);
        assert!(!controlled(&req));
        for key in [
            "RUST_TEST_THREADS",
            "RUST_TEST_SHUFFLE",
            "RUST_TEST_SHUFFLE_SEED",
            "RUST_TEST_NOCAPTURE",
        ] {
            req.env = vec![(key.into(), "2".into())];
            assert!(controlled(&req), "{key}");
        }
    }

    #[test]
    fn discovery_must_be_complete_distinct_and_safe_to_use_as_exact_names() {
        let selection = Selection::parse(&[]).unwrap();
        assert_eq!(
            selection
                .names(b"a: test\r\nb: test\r\n\r\n2 tests, 0 benchmarks\r\n")
                .unwrap(),
            ["a", "b"]
        );
        for bad in [
            &b"a: test\nb: test\n"[..],
            b"a: test\nb: test\n\n3 tests, 0 benchmarks\n",
            b"a: test\na: test\n\n2 tests, 0 benchmarks\n",
            b"a: test\nb: benchmark\n\n1 test, 1 benchmark\n",
            b"a: test\n--skip: test\n\n2 tests, 0 benchmarks\n",
            b"a: test\nb\x00: test\n\n2 tests, 0 benchmarks\n",
            b"a: test\n\xff: test\n\n2 tests, 0 benchmarks\n",
            b"a: test\n: test\n\n2 tests, 0 benchmarks\n",
            b"unparsed\na: test\nb: test\n\n2 tests, 0 benchmarks\n",
        ] {
            assert!(selection.names(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn selection_applies_or_filters_and_exact_or_substring_skips() {
        let req = request(&[
            "a::",
            "b::",
            "--skip",
            "nested",
            "--skip=flaky",
            "--include-ignored",
        ]);
        let selection = Selection::parse(&req.args).unwrap();
        assert_eq!(selection.base, ["--include-ignored"]);
        assert!(selection.matches("a::ok"));
        assert!(selection.matches("b::ok"));
        assert!(!selection.matches("c::ok"));
        assert!(!selection.matches("a::nested::t"));
        assert!(!selection.matches("b::flaky"));
        assert!(
            selection
                .names(b"a::ok: test\nb::flaky: test\n\n2 tests, 0 benchmarks\n")
                .is_none()
        );
        let req = request(&["--exact", "--skip=x"]);
        let selection = Selection::parse(&req.args).unwrap();
        assert!(!selection.matches("x"));
        assert!(selection.matches("x::t"));
        assert_ne!(selection.exact_count(), Some(1));
        for bad in ["--skip", "--color", "--list", "--unknown"] {
            assert!(Selection::parse(&request(&[bad]).args).is_none());
        }
    }

    #[test]
    fn expanded_argv_is_bounded_before_launch() {
        let req = request(&["--exact", "a", "b"]);
        assert!(fits(&req, &req.args));
        assert!(!fits(&req, &["x".repeat(128 * 1024)]));
        assert!(!fits_with_limit(&req, &vec!["x".repeat(16); 8], 128));
        let mut with_env = req.clone();
        with_env
            .env
            .push(("CARGO_MANIFEST_DIR".into(), "x".repeat(128)));
        assert!(!fits_with_limit(&with_env, &req.args, 128));
    }
}
