#!/usr/bin/env bash
# No account or SDK on Linux. Only run outputs of this workflow's own fixture.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
bin=$2
handoff="$RUNNER_TEMP/handoff"
fixture=$(cd "$(dirname "$0")/darwin-smoke" && pwd -P)
work=$(mktemp -d "$RUNNER_TEMP/jr-link.XXXXXXXX")
cd "$work"
export JUSTRUST_HOME="$work/home"

case $1 in
  prepare)
    test "$(uname -s)" = Linux
    python3 -IS "$fixture/../test-darwin-worker.py"
    mkdir "$handoff"
    # Keep the two bad imports out of normal builds, even with --all-features.
    for dir in smoke rustup-pin missing-framework missing-symbol sdk-only; do
      mkdir "$dir"
      cp -R "$fixture"/{Cargo.toml,Cargo.lock,build.rs,answer.c,foundation.m,src} "$dir"
    done
    printf '[toolchain]\nchannel = "stable"\n' > rustup-pin/rust-toolchain.toml
    sed -i 's/"CoreFoundation"/"JustrustMissingFramework"/' missing-framework/src/main.rs
    sed -i 's/CFAbsoluteTimeGetCurrent/CFJustrustMissingSymbol/g' missing-symbol/src/main.rs
    # A real SDK import outside the Linux allowlist. Do not weaken normal
    # framework links or make the main fixture require an SDK.
    cp "$fixture/coremedia.rs" sdk-only/src/main.rs
    expect_link_error() (
      cd "$work/$1"
      run="$1-${cpu//_/}"
      if JUSTRUST_RUN_ID_OVERRIDE="$run" CARGO_TERM_COLOR=never \
          "$bin" build "${args[@]}" --release --features=framework; then
        echo "$target: $1 linked unexpectedly" >&2
        exit 1
      fi
      "$bin" log "$run" | grep -E "$2"
    )
    cd smoke
    # A required official pin uses the same target installation, Zig and
    # rust-lld as a Linux worker. Never supply SDKROOT or a custom linker.
    export JUSTRUST_ON_REMOTE_AGENT=1 JUSTRUST_TOOLCHAIN=1.99.0
    export JUSTRUST_TOOLCHAIN_REQUIRED=1 MACOSX_DEPLOYMENT_TARGET=12.3
    for cpu in x86_64 aarch64; do
      target="$cpu-apple-darwin"
      args=(--target="$target" --bin=darwin-smoke --locked)
      "$bin" build "${args[@]}" --release
      cp "target/$target/release/darwin-smoke" "$handoff/$cpu.portable"
      "$bin" build "${args[@]}" --release --features=framework,headers,objc
      cp "target/$target/release/darwin-smoke" "$handoff/$cpu.framework"
      # A project Rustup pin must keep the Darwin C tools even when no
      # JustRust compiler is selected. Do not reuse the managed output.
      (
        cd "$work/rustup-pin"
        unset JUSTRUST_TOOLCHAIN JUSTRUST_TOOLCHAIN_REQUIRED RUSTUP_TOOLCHAIN
        "$bin" build "${args[@]}" --release --features=framework,headers,objc
        cp "target/$target/release/darwin-smoke" "$handoff/$cpu.rustup.framework"
      )
      "$bin" test "${args[@]}" --features=framework,headers,objc --no-run --message-format=json > tests.jsonl
      harness=$(jq -ers '[.[] | select(.reason == "compiler-artifact" and .profile.test
        and .target.name == "darwin-smoke") | .executable] |
        if length == 1 then .[0] else error("expected one test executable") end' tests.jsonl)
      test -x "$harness"
      cp "$harness" "$handoff/$cpu.harness"

      run=smoke-${cpu//_/}
      JUSTRUST_RUN_ID_OVERRIDE="$run" "$bin" __macos-link "${args[@]}" --features=framework
      path="$JUSTRUST_HOME/runs/$run/macos.jrlink"
      test -s "$path"
      test ! -x "$path"
      "$bin" macos-link inspect "$path" | tee inspect.txt
      grep -F "$target macOS 12.3" inspect.txt
      grep -Fx 'framework: CoreFoundation' inspect.txt
      grep -Fx 'library: System' inspect.txt
      cp "$path" "$handoff/$cpu.jrlink"

      (
        cd "$work/sdk-only"
        run=hybrid-${cpu//_/}
        JUSTRUST_RUN_ID_OVERRIDE="$run" "$bin" __macos-link "${args[@]}" --linux-first
        path="$JUSTRUST_HOME/runs/$run/macos.jrlink"
        "$bin" macos-link inspect "$path" | grep -Fx 'framework: CoreMedia'
        cp "$path" "$handoff/$cpu.sdk.jrlink"
      )

      expect_link_error missing-framework 'framework not found.*JustrustMissingFramework'
      expect_link_error missing-symbol 'undefined symbol: _?CFJustrustMissingSymbol'
    done
    ;;
  finish)
    test "$(uname -s)" = Darwin
    case $(uname -m) in
      arm64) cpu=aarch64 ;;
      x86_64) cpu=x86_64 ;;
      *) exit 1 ;;
    esac
    # Check the same ABI assertions and function signatures against Apple's SDK.
    xcrun --sdk macosx clang -fsyntax-only -Werror=incompatible-function-pointer-types \
      -mmacosx-version-min=12.3 -D"EXPECTED_CPU=__${cpu}__" -DCHECK_FRAMEWORK_HEADERS "$fixture/answer.c"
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
    # Actions strips execute bits. Restore those only, without relinking or
    # re-signing any of the executables produced on Linux.
    for kind in portable framework rustup.framework harness; do
      file="$handoff/$cpu.$kind"
      chmod 700 "$file"
      lipo "$file" -verify_arch "$(uname -m)"
      xcrun vtool -show-build "$file" | grep -F 'minos 12.3'
    done
    otool -L "$handoff/$cpu.framework" | tee imports.txt
    for name in CoreFoundation Security IOKit SystemConfiguration CoreGraphics CoreAudio AudioUnit Foundation; do
      grep -F "/$name.framework/" imports.txt
    done
    grep -F '/usr/lib/libobjc.A.dylib' imports.txt
    for kind in portable framework rustup.framework; do
      mkdir "$kind"
      (cd "$kind" && "$handoff/$cpu.$kind")
      grep -Fx "$cpu" "$kind/ran"
    done
    "$handoff/$cpu.harness" --exact darwin_c_archive | tee test.log
    grep -F '1 passed' test.log
    ;;
  *) exit 1 ;;
esac
