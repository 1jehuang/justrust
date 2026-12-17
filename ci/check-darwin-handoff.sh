#!/usr/bin/env bash
# No account or SDK on Linux. Transfer only the known fixture's link inputs
# between jobs in this workflow. Never run customer code in this check.
set -euo pipefail
bin=$2
handoff="$RUNNER_TEMP/handoff"
work=$(mktemp -d "$RUNNER_TEMP/jr-link.XXXXXXXX")
cd "$work"
export JUSTRUST_HOME="$work/home"

case $1 in
  prepare)
    test "$(uname -s)" = Linux
    mkdir -p src empty-sdk "$handoff"
    cat > Cargo.toml <<'TOML'
[package]
name = "darwin-smoke"
version = "0.1.0"
edition = "2021"
[workspace]
TOML
    cat > src/main.rs <<'RS'
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" { fn CFAbsoluteTimeGetCurrent() -> f64; }
fn main() {
    assert!(unsafe { CFAbsoluteTimeGetCurrent() } > 0.0);
    std::fs::write("ran", std::env::consts::ARCH).unwrap();
}
RS
    # Exercise the actual worker entry point with the workflow's Rust target
    # libraries. No Zig is needed for this pure Rust capture-only fixture.
    for cpu in x86_64 aarch64; do
      run=smoke-${cpu//_/}
      JUSTRUST_ON_REMOTE_AGENT=1 JUSTRUST_RUN_ID_OVERRIDE="$run" \
        JUSTRUST_TOOLCHAIN=system SDKROOT="$work/empty-sdk" MACOSX_DEPLOYMENT_TARGET=12.3 \
        "$bin" __macos-link --target="$cpu-apple-darwin" --bin=darwin-smoke
      path="$JUSTRUST_HOME/runs/$run/macos.jrlink"
      test -s "$path" && test ! -x "$path" || exit 1
      "$bin" macos-link inspect "$path" | tee inspect.txt
      grep -F "$cpu-apple-darwin macOS 12.3" inspect.txt
      grep -Fx 'framework: CoreFoundation' inspect.txt
      cp "$path" "$handoff/$cpu.jrlink"
    done
    ;;
  finish)
    test "$(uname -s)" = Darwin
    case $(uname -m) in
      arm64) cpu=aarch64 ;;
      x86_64) cpu=x86_64 ;;
      *) exit 1 ;;
    esac
    path="$handoff/$cpu.jrlink"
    "$bin" macos-link inspect "$path"
    if JUSTRUST_LOCAL=off "$bin" macos-link finish "$path" --out blocked; then exit 1; fi
    test ! -e blocked
    "$bin" macos-link finish "$path" --out app
    test ! -e ran
    if "$bin" macos-link finish "$path" --out app; then exit 1; fi
    otool -L app | grep -F CoreFoundation.framework
    xcrun vtool -show-build app | grep -F 'minos 12.3'
    ./app
    grep -Fx "$cpu" ran
    ;;
  *) exit 1 ;;
esac
