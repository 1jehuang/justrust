#!/usr/bin/env bash
# Exercise this checkout's actual CLI on a disposable Mac with no account or signing keys.
set -euo pipefail
[[ $GITHUB_ACTIONS == true && ${RUNNER_ENVIRONMENT:-} == github-hosted && $(uname -s) == Darwin ]]
bin=$1
case $(uname -m) in
    arm64) cpu=aarch64 ;;
    x86_64) cpu=x86_64 ;;
    *) exit 1 ;;
esac
target="$cpu-apple-darwin"
work=$(mktemp -d "$RUNNER_TEMP/jr-finisher.XXXXXXXX")
export JUSTRUST_HOME="$work/config"
cd "$(dirname "$0")/mac-xcode-smoke"
# Exercise the customer-side process directly with an isolated installation.
# No SSH login, developer account or distribution identity on this runner.
mkdir -p "$work/.local/bin"
ln -s "$bin" "$work/.local/bin/justrust"
HOME="$work" /usr/bin/python3 -IS ../test-darwin-worker.py "$RUNNER_TEMP/handoff/$cpu.sdk.jrlink" "$target"
"$bin" setup set macos-finish local
xcode=(macos-link xcode --project MacSmoke.xcodeproj --scheme MacSmoke --target "$target")
"$bin" "${xcode[@]}" --dry-run | tee "$work/snapshot"
digest=$(awk '/sha256 / {print $NF}' "$work/snapshot")
[[ $digest =~ ^[a-f0-9]{64}$ ]]
if JUSTRUST_LOCAL=off "$bin" "${xcode[@]}" --sha256 "$digest"; then exit 1; fi
if "$bin" "${xcode[@]}" --sha256 "0$digest"; then exit 1; fi
"$bin" "${xcode[@]}" --sha256 "$digest" --test --product MacSmoke --out "$work/app" 2>&1 | tee "$work/xcode.log"
grep -E 'testAnswer.*passed' "$work/xcode.log"
"$work/app" | grep -Fx 'mac-xcode-smoke: 42'
source="$RUNNER_TEMP/handoff/$cpu.framework"
sha=$(/usr/bin/shasum -a 256 "$source" | awk '{print $1}')
args=(macos-link native --target "$target" --input "$source" --sha256 "$sha")
# Signing and verification do not compile or implicitly run the program.
JUSTRUST_LOCAL=off "$bin" "${args[@]}" --ad-hoc --verify --out "$work/signed"
/usr/bin/codesign --verify --strict "$work/signed"
"$bin" "${args[@]}" --run --mac local
if "$bin" "${args[@]}" --ad-hoc --out "$work/signed"; then exit 1; fi
if "$bin" "${args[@]}" --ad-hoc --gatekeeper --out "$work/rejected" 2>"$work/assess"; then exit 1; fi
cat "$work/assess"
grep -F 'spctl (exit' "$work/assess"
test ! -e "$work/rejected"
