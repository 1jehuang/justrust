# Build macOS binaries on hosted Linux

For approved accounts that need native Apple Silicon execution, see
[managed Mac jobs](managed-macos.md). Ordinary cross-builds do not require it.

To get help reproducing a failed cross-build, see [time-limited hosted
testing](hosted-support.md). You can authorize retries of one frozen build
without giving the maintainer your repository or credentials.

Use `justrust build` for a finished Mach-O binary if your program only needs
`libSystem`. If it needs Apple frameworks **only at the final link**, use
`justrust macos-link` to compile on hosted Linux and link on a Mac you manage.
If build scripts need Xcode or Apple SDK headers, build natively on a Mac instead.

At the workspace root, replace `myapp` with your Cargo binary name. Choose
`aarch64-apple-darwin` for Apple Silicon or `x86_64-apple-darwin` for Intel.
The worker platform and the output target are separate:

```sh
justrust login                         # if not already signed in
justrust remote use hosted --platform linux
target=aarch64-apple-darwin
```

Both routes sync source and run build scripts on hosted Linux. Keep signing
keys and SDKs out of the workspace. If set, `JUSTRUST_HOST_PLATFORM` must be
`linux`.

## Compile and link on Linux

```sh
justrust check --remote --target "$target"
justrust clippy --remote --target "$target"
justrust build --remote --target "$target" --release --bin myapp
file "target/$target/release/myapp"
justrust test --remote --target "$target" --no-run
```

The worker uses Rust's Mach-O linker and Zig's `libSystem` stub, not a full
Apple SDK. The default hosted toolchain selection installs matching Rust
target libraries. An explicit `JUSTRUST_TOOLCHAIN=system` opts out of
managed cross tools. Omit `--release` for a debug build. `test --no-run` returns
the selected test executables and prints their paths, including when a
background build already compiled them. With `--message-format=json`, read
the `executable` field of each `compiler-artifact` with `profile.test` set
to `true` instead of scanning the target directory for old harnesses.
The command does **not** run them. Run and test on a compatible Mac.

Pass exactly one `--target`. Omit `--config` and leave `CARGO_TARGET_DIR`
and `CARGO_BUILD_TARGET_DIR` unset.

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

For debug builds, tests, automatic routing, support sessions, native Mac jobs,
custom profiles or `--message-format`, omit `--target-dir`.

## Compile on Linux, link on your Mac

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

Treat both outputs as unsigned for distribution. An ad hoc linker signature
is not a Developer ID signature. On your Mac with Python 3, set `DEVELOPER_ID`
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
