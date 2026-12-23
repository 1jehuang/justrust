# Native macOS jobs on managed Apple Silicon

Use `justrust macos` to check a project, **run its tests on macOS**, or build
one release executable for `aarch64-apple-darwin`. This is an explicit,
account-gated service, not a change to ordinary `justrust` builds. It does
not use SSH, require you to supply a Mac, change your platform defaults, or
fall back to Linux or a local build. For cross-compilation or linking on a
Mac you control, see [Build macOS binaries on hosted Linux](macos-linux.md).

**Availability:** The client ships in v0.1.122. Native service access is not
generally available. The offline preview works without access. Approved jobs
send source to a third-party Mac provider (NoMac), not the ordinary Linux
fleet. The guest uses Rust 1.98.1 and Apple command line tools. The default
execution budget is seven minutes, including tool setup. Download outputs
promptly: the service keeps build logs and artifacts for at most one hour
after receiving them, including time spent confirming VM cleanup.

## Review the upload first

From the project directory containing the tracked `Cargo.toml` and
`Cargo.lock`, run:

```sh
justrust macos check --dry-run
```

This works offline, does not need a login, and uses no build quota. It lists
included paths, file count, raw source and compressed sizes, and the SHA-256
of the compressed snapshot. Review both the list and the files themselves.
A later submission takes a fresh snapshot, so edits can change the digest.

- The snapshot uses **current working-tree bytes**, including uncommitted
  edits to Git-tracked files beneath the current directory. Untracked files,
  deleted files, submodules, symlinks, hardlinks and special files are not
  sent. Selecting a package does not narrow this directory.
- The client excludes `target`, `.git`, `.env*`, `.ssh`, `.aws`, `.gnupg`,
  `.justrust`, `.cargo/credentials*` and common credential and private-key
  files. **These filters cannot identify every secret.** Do not submit files
  containing credentials, private registry tokens, or material you are not
  authorized to share with the managed Mac service.
- Current clients can send **8,192 files and 64 MiB of raw file data**.
  The service limits the compressed binary envelope to 72 MiB, including
  paths and framing. Older JSON clients retain their 4,096-file, 16 MiB
  JSON and 2 MiB compressed limits. This is separate from ordinary hosted
  mirrors, support captures and the Xcode finisher.
- Names must be safe relative UTF-8 paths, at most 512
  bytes total and 255 per component. Avoid case or Unicode normalization
  collisions, backslashes, colons and control characters.

To omit large non-build assets, add paths to `.justrustignore` in the
directory where you run the command. It works even when the ignore file is
untracked. For example, if neither directory is needed at compile or test time:

```text
/assets/demos/
/assets/readme/
```

Re-run the preview. Keep both Cargo files and any data used by build scripts,
tests or `include_bytes!`. Exclusion rules never opt a secret back in. The
same ignore file also affects ordinary source mirroring.

## Submit a job

Sign in with `justrust login` or use the normal `JCODE_API_KEY` environment
setting. Signing in is **not** sufficient: the account also needs prior
managed Mac authorization under the current service policy. The client
checks access and binary upload support before collecting source. There is
no flag to grant access or accept terms. Each admitted job uses **one hosted
build** from your account.
Choose the operation you need:

```sh
justrust macos check
justrust macos test -p mycrate --features fast,serde
justrust macos build --bin myapp --out ./myapp-mac
```

Jobs run in a fresh managed macOS environment with `--locked`. Public
dependencies can be downloaded there. Private registry credentials and your
local environment are not forwarded. `-p` or `--package` selects one
package. `--features` accepts up to 32 distinct names, comma-separated or
repeated. Names use ASCII letters, digits, `_` or `-`, cannot start with
`-`, and are at most 64 characters. Arbitrary Cargo arguments, shell
commands, target overrides and signing requests are not supported.

`build` always uses the release profile. Give `--out` a **new filename in
an existing directory**. The client verifies the job ID, size (up to 3 MiB),
SHA-256 and Apple Silicon macOS Mach-O executable structure before installing
the file. It never overwrites or runs it. Integrity checks do not make an
untrusted executable safe. Distribution signing and notarization are separate.

## Recover, download or cancel

The CLI prints a 32-character job ID and recovery commands to standard error
**before submission**. Keep the ID. If the connection drops, check that ID
before starting another job, which would use a new ID and may consume another
build. Interrupting the client does not cancel the job. To return immediately
after submission, use `--detach` instead of `--out`:

```sh
justrust macos build --bin myapp --detach
```

Use the same account and substitute the printed ID for `ID`:

```sh
justrust macos status ID                  # read only
justrust macos wait ID                    # resume polling and show results
justrust macos wait ID --out ./myapp-mac  # download a successful build
justrust macos cancel ID                  # request cancellation
```

Foreground commands and `wait` poll for up to 20 minutes. A timeout does
not discard the job. You can wait again, including to retry a download to a
new path. `status` and `cancel` report the current state without waiting for
cleanup. Check again if cancellation is still pending. Terminal build or test
output goes to standard output (up to 64 KiB, with terminal controls escaped).
A failed job returns a nonzero exit status. A cancelled job returns 130.
