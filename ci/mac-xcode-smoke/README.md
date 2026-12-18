# Offline macOS acceptance fixture

Run from the repository root in Bash on each native Intel and arm64 macOS
runner with full Xcode selected. The shared `MacSmoke` scheme has no package
dependencies or build scripts. It builds a C tool and tests the shared C
function in one hostless Objective-C XCTest.

```bash
set -euo pipefail
dd=$(mktemp -d "$RUNNER_TEMP/mac-xcode.XXXXXXXX")
args=(-project ci/mac-xcode-smoke/MacSmoke.xcodeproj -scheme MacSmoke
      -configuration Release -sdk macosx -destination "platform=macOS,arch=$(uname -m)"
      -derivedDataPath "$dd")
xcodebuild "${args[@]}" CODE_SIGNING_ALLOWED=NO build
exe="$dd/Build/Products/Release/MacSmoke"
lipo "$exe" -verify_arch "$(uname -m)"
"$exe" | grep -Fx 'mac-xcode-smoke: 42'
xcodebuild "${args[@]}" test
```

Expect `** BUILD SUCCEEDED **`, `mac-xcode-smoke: 42`, a passing
`MacSmokeTests/testAnswer` and `** TEST SUCCEEDED **`. Xcode signing is off for
the tool (the arm64 linker can still emit an ad hoc signature). The test
bundle uses ad hoc signing (`-`), not a team, certificate or profile.

## Separate App Sandbox check

**Disposable GitHub-hosted macOS runners only, never a developer machine.**
The script checks the runner environment before doing any work. Do not fake
those variables. macOS may create an app container in the runner's home.

```bash
bash ci/mac-xcode-smoke/check-sandbox.sh
```

Expect `mac-app-sandbox: allowed, denied, allowed`. The script ad hoc signs
two copies of one probe under `$RUNNER_TEMP`. Only one has
`com.apple.security.app-sandbox`. It must get `EPERM` or `EACCES` opening a
temporary marker outside its container for read/write, while the control must
open and read it both before and after. Missing files, crashes and other errors
fail the check. Neither probe writes to the marker. The runner discards the
temporary files. This tests one macOS file access decision, not isolation of
Xcode, arbitrary builds, or distribution signing. No credentials are needed.
