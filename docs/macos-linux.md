# Build macOS binaries on hosted Linux

Choose the **target** you want to run on. JustRust chooses the worker. For
an Apple Silicon release on a [hosted account](#set-up-hosted-linux), run:

```sh
justrust build --remote --target aarch64-apple-darwin --release
```

This builds on Linux and returns native arm64 Mach-O binaries to
`target/aarch64-apple-darwin/release/`. Use `x86_64-apple-darwin` for Intel.
The output runs on a compatible Mac without Linux or emulation.

### Automatic target on a Mac

With **v0.1.133 or newer**, a hosted `build`, `check`, `clippy` or
`test --no-run` from macOS defaults to the JustRust client's architecture.
This applies to automatic routing, `--remote` and `justrust remote build`.
The client prints the inferred `--target` before dispatch to Linux:

- Apple Silicon client: `aarch64-apple-darwin`.
- Intel client, including one running under Rosetta: `x86_64-apple-darwin`.

Artifacts come back under `target/<triple>/<profile>/`, just like an explicit
target. One `--target` overrides this choice. If Cargo config sets `build.target`,
uses includes, or cannot be read, pass the target explicitly rather than relying
on inference. Omit `--config` and `-C`. Hosted commands do not forward
`CARGO_BUILD_TARGET`. Local builds and custom SSH backends are unchanged.

This never requests native test execution. An untargeted `test --remote`
still runs Linux tests. Use `test --remote --target aarch64-apple-darwin`
to request execution on a hosted Mac, which requires native Mac access.

### Optional local cache warming on a Mac

This is separate from hosted prediction. For a **trusted standalone package**
on AC power, v0.1.133 can prepare one edit after a successful local request:

```sh
JUSTRUST_BUILDD_PREBUILD=1 justrust check --local="checking native edits"
JUSTRUST_BUILDD_PREBUILD=1 justrust build --local="iterating on my Mac library"
JUSTRUST_BUILDD_PREBUILD=1 justrust test --release --lib --local="native test loop"
```

Pick the command that matches your loop and repeat it after each edit. Each
new build request replaces the previous permission. Omit the variable or
set it to 0 on the next build to
opt out. Use `justrust daemon stop` to cancel without building. There is no
resident build daemon on macOS. `justrust local off` prohibits local work.

The watcher waits up to 90 seconds for a Rust edit under `src/`, including
edits made during the build. It starts at most one low-priority, two-job
`cargo --frozen` invocation in a private target, with a 60-second limit.
It requires a positive AC reading before launch and checks again while
compiling. It never requests a hosted build, runs tests, or supplies a
test verdict. Your next request still goes through normal Cargo and cache
validation. A miss is just a normal build.

Use a standard rustup installation, an existing lockfile and default Cargo
settings. The supported cases are `check`, library work in debug builds,
release builds and release test compilation (`--no-run`). Debug test and
binary links can contain private target paths, so they aren't predicted.
Workspaces with members, path or Git dependencies, custom Cargo config,
compiler wrappers, build scripts, procedural macros and cold dependencies
can all prevent warming. This is not a sandbox for untrusted code.

### Rebuild a project that uses Core Audio

Update to **v0.1.132 or newer** if `coreaudio-sys` could not find
`AudioUnit/AudioUnit.h` or `aws-lc-sys` rejected the generic Arm CPU. From
the [Jcode](https://github.com/1jehuang/jcode) workspace, for example:

```sh
justrust update
justrust build --remote --locked --bin jcode --target aarch64-apple-darwin
```

On success, `target/aarch64-apple-darwin/debug/jcode` is the Apple Silicon
executable. Keep the explicit target on v0.1.132 and older clients, or when
building from another platform. No need to disable voice capture, remove
the lockfile, install an SDK on Linux or request a hosted Mac. This builds
the binary, not an app bundle or a notarized distribution.

## Hosted Mac access denied

`403 macos_not_enabled` means your account cannot use the native Mac worker.
It doesn't prevent cross-compiling a macOS binary. On a client older than
**v0.1.127**, run `justrust update`. Remove `--host-platform` from your command.
The new client ignores old worker preferences in setup, the environment and
the hosted backend. You do not need to change your saved settings.

The release command above builds Cargo's default members. It does **not**
replay a refused request. Keep your package, binary and feature selections.
For example, with a lockfile and a [dedicated output directory](#choose-where-the-release-binary-comes-back):

```sh
justrust build --remote --release --locked --target aarch64-apple-darwin \
  -p my-package --bin myapp --target-dir "$HOME/justrust-output/myapp"
```

Use `--bin` to select one executable. On a reused target directory, `-p`
alone can leave other executables from previous builds. Check the exit
status before running anything. A failed rebuild can leave the last good
binary in place.

If only the final link needs the Apple SDK, use [JustRust v0.1.125 or newer](#compile-once-finish-only-what-needs-a-mac)
on a trusted Mac with Command Line Tools. Use a **new** output file:

```sh
justrust macos-link build \
  --mac local --target aarch64-apple-darwin -p my-package --bin myapp --locked --out ./myapp
```

`--mac` chooses only the finisher, not the build worker. Substitute
`--mac ssh:builder@my-mac` for another trusted Mac you control. The
hosted finisher is **owner-only**.

If a build script needs Xcode, build natively on a Mac with Xcode instead.
[Managed Mac jobs](managed-macos.md) are a separate, approval-only service.

To get help reproducing a failed cross-build, see [time-limited hosted
testing](hosted-support.md). You can authorize retries of one frozen build
without giving the maintainer your repository or credentials.

## Diagnose an SDK failure without rerunning the build

On the machine that launched the build, run `justrust show RUN_ID`. For a
generic failure with an explicit macOS target, the text view reads stderr
from the end of the retained log locally (up to 512 KiB since v0.1.132,
256 KiB in v0.1.131). It does not change the original result, upload the
log, charge for a build or rerun build scripts. Share only the short SDK cause
if you need help, not the full report or paths.

- **Xcode tool or SDK not found:** on your Mac, check
  `xcrun --sdk macosx --show-sdk-path`. A build script that calls Xcode tools
  needs a native build on a Mac with those tools installed.
- **SDK header not found:** for older AudioUnit failures, [update and rebuild](#rebuild-a-project-that-uses-core-audio).
  If a dependency needs headers outside the hosted subset, compile on a Mac
  with the required SDK. A link-only handoff is too late.
- **Framework not found at link time:** check the framework name and search
  paths. If only the final link needs the SDK, see
  [finish on a trusted Mac](#compile-once-finish-only-what-needs-a-mac).

A generic panic or exit 101 does not identify an SDK failure. For a retest,
confirm the effective target is `aarch64-apple-darwin` in `justrust show`.
Optional usage reporting adds coarse target and failure labels, never SDK
paths, raw compiler output or argument values. `justrust telemetry status`
shows the setting.

## Set up hosted Linux

`--remote` uses your configured backend. If you previously selected SSH or
AWS, switch to the hosted service before following these examples.

At the workspace root, replace `myapp` with your Cargo binary name. Choose
`aarch64-apple-darwin` for Apple Silicon or `x86_64-apple-darwin` for Intel:

```sh
justrust login                         # if not already signed in
justrust remote use hosted
target=aarch64-apple-darwin
```

Both routes sync source and run build scripts on hosted Linux. Keep signing
keys and SDKs out of the workspace.

## Compile and link on Linux

```sh
justrust check --remote --target "$target"
justrust clippy --remote --target "$target"
justrust build --remote --target "$target" --release --bin myapp
file "target/$target/release/myapp"
justrust test --remote --target "$target" --no-run
```

The worker uses Rust's Mach-O linker, Zig's `libSystem` stub and a
[list of supported imports](../src/darwin_cross/imports.txt) for 26 frameworks,
the Objective-C runtime and `libiconv`. Target C and Objective-C code built
with `cc` can use [partial headers](../src/darwin_cross/include) for
AudioUnit, CoreAudio, CoreFoundation, CoreGraphics, Foundation, IOKit, Security
and SystemConfiguration. The `coreaudio-sys` build script can use the audio
headers through `COREAUDIO_SDK_PATH`. This covers the `audio_unit` and
`core_audio` features used by `cpal` 0.15.3, not every Core Audio API.
No Apple SDK is bundled. Not every API in those frameworks is available and a
successful link does not guarantee support on an older deployment OS.

The default hosted toolchain selection installs matching Rust target
libraries. An explicit `JUSTRUST_TOOLCHAIN=system` opts out of managed
cross tools.

**Rustup pins (unreleased):** A standard `rust-toolchain.toml`,
`rust-toolchain` or `RUSTUP_TOOLCHAIN` selects Rust without disabling the
Darwin C tools. The Linux worker uses that compiler's `rust-lld` and adds
missing target libraries to that same Rustup toolchain. For `--offline`,
`--frozen` or `JUSTRUST_TOOLCHAIN_AUTO_INSTALL=0`, the tools and target
must already be installed on the worker. Custom compilers, SDKs and target
linkers keep their own setup.

Omit `--release` for a debug build. `test --no-run` returns
the selected test executables and prints their paths, including when a
background build already compiled them. With `--message-format=json`, read
the `executable` field of each `compiler-artifact` with `profile.test` set
to `true` instead of scanning the target directory for old harnesses.
The command does **not** run them. Run and test on a compatible Mac. Without
`--no-run`, `justrust test --remote --target aarch64-apple-darwin` requests
actual execution and needs native Mac access. A refusal never silently turns
into a compile-only success.

When specifying a target, pass exactly one `--target`. Omit `--config` and
leave `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR` unset.

### Choose where the release binary comes back

Starting with v0.1.124, an explicit `justrust build --remote --release` on
hosted Linux also accepts `--target-dir`. For example, with a checked-in
lockfile and a binary named `myapp`:

```sh
out="$HOME/justrust-output/myapp"
justrust build --remote --locked --release --target aarch64-apple-darwin \
  --bin myapp --target-dir "$out"
file "$out/aarch64-apple-darwin/release/myapp"
```

Use a dedicated output directory outside the synced projects, or exclude it
with `.justrustignore` at the sync root. You can also use `--target-dir target`
or a directory under `target/` if Cargo has tagged that tree as a cache or
Git ignores the directory and it contains no tracked files. Avoid symlinks
and `..` components.
The worker uses a separate directory keyed by a hash instead of receiving
your local output argument. JustRust returns validated binaries and shared
libraries, not Cargo's working cache. Use the same directory for warm builds.

Use v0.1.126 or newer when starting a default-output release and a redirected
release together on a fresh workspace. Older Linux workers could fail creating
`target/justrust-darwin` while Cargo initialized `target/` for the other build.
If you cannot update yet, let the first default-output build finish before
starting the redirected build.

For debug builds, tests, automatic routing, support sessions, native Mac jobs,
custom profiles or `--message-format`, omit `--target-dir`.

## Compile once, finish only what needs a Mac

```sh
mac=ssh:builder@my-mac  # or local when running JustRust on your own Mac
justrust macos-link build --target "$target" --bin myapp --locked \
  --mac "$mac" --out ./myapp
```

This uses a release-based profile. Choose a **new file** in an existing
directory. The command prints the executable's SHA-256 and path on success.
Use `-p`, `-F`, `--no-default-features` and `MACOSX_DEPLOYMENT_TARGET` as for
`prepare` below. Omit `--locked` if your project has no lockfile.

1. Linux compiles the dependencies and binary, then tries `rust-lld`. If it
   succeeds and you requested no native actions, JustRust returns the checked
   Mach-O without contacting a Mac.
2. For a missing framework, library or symbol in a supported SDK link plan,
   JustRust sends the already compiled objects, archives and link instructions
   to the selected Mac for `ld`. If the Linux link succeeded but you requested
   a native action, only the executable goes to the Mac instead.
3. JustRust checks the run, target, length and SHA-256 before publishing the
   result. A failed native operation never publishes `--out`. There is no
   automatic execution retry or switch to another Mac.

Compiler failures, missing headers and unsupported linker options are not
repaired by a final SDK link. If a build script needs Xcode, an unavailable
header or another macOS-only tool **during compilation**, use a native build.

### Choose the finishing Mac

`--mac` takes precedence over `JUSTRUST_MACOS_FINISH`, then the saved setting,
then `hosted`. On Unix, save or remove a default with:

```sh
justrust setup set macos-finish ssh:builder@my-mac
justrust setup show
justrust setup unset macos-finish
```

- `hosted` requests a separately admitted Mac run only when needed. Keep the
  build backend set to hosted **Linux**. A denied request does not enroll the
  account, use a managed guest or fall back to a local build.
- `local` means this Mac. `justrust local off` blocks local linking, hardware
  probe compilation and Xcode. It does not block checks on an existing binary.
- `ssh:[user@]host` uses noninteractive SSH to your own Mac. Verify its host
  key in advance. Put the port and key selection in your SSH config, not the
  argument. Agent forwarding is disabled. For SDK linking or Developer ID
  signing, install JustRust on that Mac at `~/.local/bin/justrust` or, if
  absent, `~/.cargo/bin/justrust`.

Use a non-root Mac account with `/usr/bin/python3` and Command Line Tools.
The finishing Mac's own no-local policy applies. Native execution, tests and
Xcode require a matching CPU. Use an Intel Mac for Intel execution. The private
hosted Mac is Apple Silicon and has Command Line Tools, not full Xcode.

**Use only code you trust.** A digest checks bytes, not authorship or safety.
The worker uses private temporary directories and a reduced environment, not
an isolation boundary. A program, test or Xcode build phase runs with the
finishing user's privileges. Do not give untrusted code access to signing keys.

### Run, verify or test

```sh
# Sign a new copy for testing, verify it and run it with no arguments.
justrust macos-link build --target "$target" --bin myapp --mac "$mac" \
  --ad-hoc --verify --run --out ./myapp-tested

# Use the trusted digest of an existing thin executable, without recompiling.
justrust macos-link native --target "$target" --mac "$mac" \
  --input ./myapp-tested --sha256 "$APPROVED_SHA256" --verify --run

# Compile only the selected harness on Linux, then execute it on the Mac.
justrust macos-link test --target "$target" --mac "$mac" \
  --bin myapp --locked --filter test_name
```

`--verify` uses strict `codesign` verification. `--gatekeeper` additionally
requires `spctl` to accept the image before execution or publication. An ad hoc
signature is not distribution approval. With `native`, supply `--out` only
when signing. No `--run` means the application is not launched.

`test` also accepts `--lib`, `--test NAME`, `-p`, `-F` and `--release`.
It requires Linux-linkable test binaries, not SDK link packages. Each harness
runs in an empty directory with no project fixtures or source checkout.
`--filter` is a libtest substring, not a command line. The limit is 256
harnesses and 512 MiB total. Doctests are not included.

### Hardware checks and Xcode

```sh
justrust macos-link probe all --mac "$mac"
```

On a physical Apple Silicon Mac running macOS 13 or newer, choose `metal`
for a checked GPU computation, `enclave` for signing and verification with
a temporary Secure Enclave key, or `sandbox` for a Seatbelt file-access test.
This does not sandbox your executable. The separate [App Sandbox fixture](../ci/mac-xcode-smoke/check-sandbox.sh)
tests actual entitlement enforcement on disposable Macs.

For a trusted, self-contained project, run from the directory containing its
tracked `.xcodeproj`. This route sends **source**, unlike the Cargo handoff.
Select a Mac with full Xcode and a shared scheme:

```sh
justrust macos-link xcode --project Tool.xcodeproj --scheme Tool --dry-run
# Review the listed paths and their current contents before approving this digest.
justrust macos-link xcode --project Tool.xcodeproj --scheme Tool --mac "$mac" \
  --target "$target" --sha256 "$SNAPSHOT_SHA256" --test --product Tool --out ./Tool
```

The preview uploads nothing. It includes current working bytes of eligible
Git-tracked files **under the current directory**, not only files referenced by
the scheme. `.justrustignore`, link checks and credential exclusions apply.
Review for other secrets too. Limits: 4,096 files, 16 MiB JSON, 2 MiB gzip.
A changed snapshot needs fresh approval. Omit `--test` for a Release build
without XCTest. Omit both `--product` and `--out` for logs only. Product
return supports a single thin executable, not an `.app` bundle or archive.

## Manual handoff: compile on Linux, link on your Mac

Request this explicitly. A normal `build` never substitutes an unlinked package
for an executable. `prepare` takes one `--bin` and uses a release-based profile:

```sh
justrust macos-link prepare --target "$target" --bin myapp
```

Use `-p PACKAGE`, `-F FEATURES`, `--no-default-features` and `--locked`
as needed. To select the deployment version, set `MACOSX_DEPLOYMENT_TARGET`
when preparing, not when finishing. For example, `MACOSX_DEPLOYMENT_TARGET=12.3`
selects macOS 12.3 for either target. Each preparation gets a new run ID.

`prepare` prints the path to `macos.jrlink`. It checks the hosted Linux
account, service and build request before publishing the file. If you change
accounts during a build, prepare a new package. Transfer that file to your Mac or
macOS CI runner over an authenticated channel. It contains objects, archives
and link instructions, not an executable. The limit is 512 MiB and 4,096
inputs. Copy it before your build history is cleaned up. Static archives from
`cc` build scripts are resolved inside the Cargo profile's `build` directory
on Linux. The Mac receives their validated contents, not Linux search paths.
SDK framework names and selected system libraries are supported. Custom
linker flags, third-party dynamic libraries and external search paths require
a native build.

**Only link packages from builds you trust.** The checksum detects corruption
but does not authenticate the producer. The linker is not a sandbox.

On the Mac, install justrust and Xcode Command Line Tools. Review the run ID,
target, minimum macOS version and imports before finishing:

```sh
justrust macos-link inspect macos.jrlink
justrust macos-link finish macos.jrlink --out ./myapp
```

`inspect` and `finish` work offline without a JustRust login. With the CLI and
Command Line Tools installed, the Mac needs only the package, not your source
tree, Cargo, or Rust. `finish` uses the Mac's SDK and linker without rebuilding
Rust or running the result. It requires a new output path and respects
`justrust local off`.

For a small example, [the CI fixture](../ci/darwin-smoke/src/main.rs) calls a
C function compiled on Linux. Its default build needs only `libSystem`.
Enabling `--features framework` adds a call to CoreFoundation. To prepare
that variant, run this from `ci/darwin-smoke`:

```sh
justrust macos-link prepare --target "$target" --bin darwin-smoke --features framework --locked
```

## Sign separately for distribution

Developer ID signing is available **only on a Mac you control**. On that Mac,
set the public 40-hex certificate fingerprint of your installed Developer ID
Application identity, never the key, password or provisioning profile:

```sh
justrust setup set darwin-signing-identity "$CERTIFICATE_SHA1"
```

Then, from the client, approve the exact executable and request a new copy:

```sh
justrust macos-link native --mac "$mac" --target "$target" --input ./myapp \
  --sha256 "$APPROVED_SHA256" --developer-id com.example.myapp --out ./myapp-signed
```

This signs immediately and verifies the identity chain on the selected Mac.
The identifier is your app's identifier, not a key or certificate. The signing
key stays on that Mac. Do not combine this with `--ad-hoc` or `--run`.
Notarization is separate.

### Preview a manual signature on your Mac

An ad hoc linker signature is not a Developer ID signature. On your Mac
with Python 3, set `DEVELOPER_ID`
to your full Developer ID Application identity and `APPROVED_SHA256` to the
trusted digest of the **executable**, not the link package. For example, preview
signing an Apple Silicon binary copied or linked as `./myapp`:

```sh
justrust sign-release --target aarch64-apple-darwin --input ./myapp \
  --output ./myapp-signed --sha256 "$APPROVED_SHA256" \
  --identity "$DEVELOPER_ID" --identifier com.example.myapp
```

Use your own identifier. Add `--execute` to sign and verify a new copy using
the Mac's keychain. Notarization is a separate step.
