#!/usr/bin/env bash
# Build only the upstream rsync needed for the --secluded-args parser test.
set -euo pipefail

version=3.5.2
# Verified against Samba's detached signature and Homebrew/core's source SHA-256.
sha256=a10d591825251e070f74c98df3daad195def4ed81b4a2de16169026aea33f6c8
archive="rsync-$version.tar.gz"
work=$(mktemp -d "${RUNNER_TEMP:?}/rsync-build.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
cd "$work"

curl -fsSL --retry 3 --connect-timeout 15 --max-time 60 \
  -o "$archive" "https://download.samba.org/pub/rsync/src/$archive"
printf '%s  %s\n' "$sha256" "$archive" | shasum -a 256 -c -
tar -xzf "$archive"
cd "rsync-$version"

./configure --quiet --with-included-popt --with-included-zlib --disable-md2man \
  --disable-openssl --disable-xxhash --disable-zstd --disable-lz4 --disable-idn \
  --disable-acl-support --disable-xattr-support --disable-roll-simd --disable-md5-asm
make -s -j 3 rsync
mkdir -p "$RUNNER_TEMP/rsync-bin"
install -m 755 rsync "$RUNNER_TEMP/rsync-bin/rsync"
