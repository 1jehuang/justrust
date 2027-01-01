# Test a build with JustRust support

**No customer action is needed to check the service.** Maintainers can run
the [hosted validation workflow](../.github/workflows/hosted-linux-validation.yml)
on `stable` in `mac-client` mode. It uses only pinned sample projects and the
CI account. On Apple Silicon it simulates the native Mac 403 without a login,
then checks [target-only builds](macos-linux.md#hosted-mac-access-denied),
check, clippy and test compilation despite legacy Mac settings. It verifies
concurrent releases, a deliberate compile failure, a corrected rebuild and a
CoreMedia link using the runner's SDK. The returned apps and test harnesses
run without hosted credentials. This checks the build paths, not your account,
machine or project. A native host refusal happens before source sync, so there
is no uploaded build from that request for support to rerun.

## Testing your own project

### Use a retained build

If the failing client printed a [replay ID](remote.md#recompile-a-hosted-build-by-id),
you can use that build without recreating or sharing your checkout. First
verify the ID under your own login. Only approve builds you trust:

```sh
justrust replay BUILD_ID --info
justrust support replay BUILD_ID --retries 2
```

This starts one compile immediately on hosted Linux, then permits up to two
one-use retries of that same snapshot on failure. The usual quota applies
each time. Leave this terminal open. Share only the printed **Support ID**
privately, not credentials or build logs. From the same directory, use
`justrust support status` or `justrust support stop`. Approval expires in
at most one hour. Closing the watch or deleting the snapshot prevents future
retries, not a build already submitted. No retry renews snapshot retention.

This mode uses the supported targets below and the watch command restrictions,
not the tracked-only limits of `support preview`. It adds `--locked` if needed
and never runs tests or programs. Build scripts and macros still run remotely.
It cannot turn a Linux cross build into native execution. For a one-off
compilation without authorizing a support session, use `justrust replay BUILD_ID`.

### Use your current checkout

Start in a self-contained project root with your own hosted login. Builds use
your normal quota on your account's Linux worker. An Apple Silicon **target**
does not enable a native Mac worker. Only you can start a support session
(`watch` or `start`, v0.1.123 or newer). You can also verify a release without
opening a session.

## Verify two Apple Silicon releases without a support session

With JustRust v0.1.127 or newer, save the standalone
[release verifier](../scripts/verify-hosted-mac.py) outside the checkout.
From the root of a trusted, self-contained Git workspace, replace `my-tool`
with a package that produces a binary:

```sh
python3 /path/to/verify-hosted-mac.py --package my-tool
```

This is an **offline preview**. Check the listed files for sensitive content
and missing inputs. To approve the upload, repeat the command with
`--approve SHA256_FROM_PREVIEW`. The script rechecks the digest on a private
temporary copy under your home directory (or `JCODE_SCRATCH_DIR`). This must
be outside the project, under `/Users` or `/home`. It uses your hosted Linux
quota for up to two locked release builds: the selected package, then the
default workspace members with an absolute `--target-dir`. Both must return
fresh arm64 Mach-O executables.
The verifier checks the receipts and file headers, not runtime behavior,
signing or distribution. It discards its temporary files and binaries.

Share just the `RESULT` lines privately. Don't send the preview, source,
credentials, logs or binaries. This does not authorize support retries. The
tracked-file and size restrictions below apply. Projects requiring untracked
files or neighboring checkouts need a [direct build](macos-linux.md) instead.

## Reproduce one build with support

```sh
justrust support preview
justrust support watch --target aarch64-apple-darwin --retries 2 -- build --release
```

1. Review the preview and the files themselves for credentials or sensitive
   content. Preview is offline and applies to **watch only**. A watch captures
   fresh working-tree bytes and prints the digest it uses.
2. The first attempt starts immediately. Share the printed **Support ID**
   privately with the maintainer, not your API key. On failure, leave the
   terminal open. This example allows at most **three hosted builds** total.
3. After a failure, support can request one retry at a time. Your foreground
   CLI repeats the same command with the same target, tracked files and
   lockfile in a fresh temporary directory. Later edits are not sent. Support
   cannot supply a new command or inspect your checkout. The hosted tools,
   caches and external services may change between attempts.
4. Success, hitting the limit, Ctrl+C, stopping the session or expiry ends the
   watch. Use `justrust log ID` with the printed build run ID for details.
   A watch **discards artifacts** with the temporary copy. Use directory
   routing instead to keep your binary.

Choose one to five extra attempts. Pass a subcommand after `--`, for example
`-- check -p engine`, `-- build --bin app --features fast` or `-- test --no-run`.
Watch adds `--locked` when needed. Other commands are unaffected.

Watch includes regular Git-tracked files below this directory, including
uncommitted edits. Both `Cargo.toml` and `Cargo.lock` must be tracked. Limits:
8,192 files, 8 MiB per file, 64 MiB total, 8 MiB Git listing, 1 MiB
`.justrustignore`. Links, submodules, excluded mirror paths, `target`, `.env*`
and common credential files are omitted. Filtering cannot detect all secrets.

## Route the builds you start in this directory

```sh
justrust support start --target aarch64-apple-darwin
justrust build --release
justrust test --no-run
justrust support status
justrust support stop
```

This mode authorizes **no retries**. Each time you invoke `justrust build`,
`check`, `clippy` or a supported `test` here, the client checks the session,
adds the approved target if omitted and requires hosted Linux. Normal hosted
sync rules apply, **including non-ignored untracked files**. Exclude sensitive
files with `.justrustignore`. The mirror is not widened to sibling projects.
Release binaries return to `target/<target>/release/`.

Support can pause, resume or close the trial. While paused, after a login
change or when the policy cannot be verified, enrolled commands fail instead
of silently falling back. `--local=reason` remains a local request subject to
your local policy. `--auto` and other explicit targets use ordinary routing.
The Cargo shim, background predictions, `justrust run` and `justrust remote`
are not enrolled.

## Limits and stopping

- The approval lasts **one hour** at most. Use `justrust support stop` in the
  same directory to remove permission even offline. An already submitted
  job may finish. Stop a session before changing modes or after a hard kill.
  No background process retries jobs. Lost retry permissions are not reissued.
- Support receives the target, command kind, version, run ID, exit code,
  result category, timestamps and session state, not raw command arguments,
  environment, logs or source. The bounded reports are available until the
  original expiry even after stopping. This does not change ordinary hosted
  processing, retention or account-private records.
- If necessary, run `justrust update` for v0.1.127 or newer, `justrust login` and
  `justrust remote use hosted`. Omit manifest, config and output directory overrides.
  Unset `CARGO_BUILD_TARGET`, `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR`.
- Use `x86_64-unknown-linux-gnu` to run tests on Linux. For
  `aarch64-apple-darwin` and `x86_64-apple-darwin`, `test --no-run` compiles
  tests without executing them. For `wasm32-unknown-unknown` use build,
  check or clippy. A Linux run never substitutes for native macOS tests.
- Need a framework for the final link? [Prepare a package and finish the
  link on a trusted Mac](macos-linux.md#manual-handoff-compile-on-linux-link-on-your-mac).
  SDK-dependent build scripts and native execution still require macOS.
