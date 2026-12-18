#!/usr/bin/env bash
# The project builds offline. Run App Sandbox only on disposable runners.
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d "${RUNNER_TEMP:?}/mac-xcode.XXXXXXXX")
args=(-project MacSmoke.xcodeproj -scheme MacSmoke -configuration Release -sdk macosx
      -destination "platform=macOS,arch=$(uname -m)" -derivedDataPath "$work/dd"
      -disableAutomaticPackageResolution -skipPackageUpdates)
xcodebuild "${args[@]}" CODE_SIGNING_ALLOWED=NO build
exe="$work/dd/Build/Products/Release/MacSmoke"
lipo "$exe" -verify_arch "$(uname -m)"
"$exe" | grep -Fx 'mac-xcode-smoke: 42'
xcodebuild "${args[@]}" test | tee "$work/test.log"
grep -E 'testAnswer.*passed' "$work/test.log"
grep -F '** TEST SUCCEEDED **' "$work/test.log"
