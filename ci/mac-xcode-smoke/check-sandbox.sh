#!/usr/bin/env bash
# Disposable GitHub-hosted Macs only. macOS may create a per-user app container.
set -euo pipefail
if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_ENVIRONMENT:-} != github-hosted ||
      ${RUNNER_OS:-} != macOS || ${RUNNER_TEMP:-} != /* || $(uname -s) != Darwin ]]; then
  echo 'App Sandbox probe requires a disposable GitHub-hosted macOS runner' >&2
  exit 2
fi

umask 077
src=$(cd "$(dirname "$0")/sandbox" && pwd -P)
work=$(mktemp -d "$RUNNER_TEMP/jr-sandbox.XXXXXXXX")
marker="$work/marker"
control="$work/Control.app"
sandbox="$work/Sandbox.app"
printf x > "$marker"

# Compile once and duplicate the bundle before signing or running either copy.
mkdir -p "$control/Contents/MacOS"
cp "$src/Info.plist" "$control/Contents/Info.plist"
xcrun --sdk macosx clang -Wall -Wextra -Werror "$src/probe.c" -o "$control/Contents/MacOS/Probe"
cp -R "$control" "$sandbox"
codesign --force --sign - --timestamp=none "$control"
codesign --force --sign - --timestamp=none --entitlements "$src/AppSandbox.entitlements" "$sandbox"
codesign --verify --strict "$control" "$sandbox"

"$control/Contents/MacOS/Probe" "$marker"
status=0
"$sandbox/Contents/MacOS/Probe" "$marker" || status=$?
if [[ $status != 77 ]]; then
  echo "Expected EPERM or EACCES opening the marker, probe exited $status" >&2
  exit 1
fi
"$control/Contents/MacOS/Probe" "$marker"
echo 'mac-app-sandbox: allowed, denied, allowed'
