#!/usr/bin/env bash
# Verify the Verus proofs and flag drift between the proven model and src/.
set -euo pipefail
cd "$(dirname "$0")"
VERSION=0.2026.11.29.f823b28
VERUS_DIR=${VERUS_DIR:-$HOME/.local/share/verus/verus-x86-linux}
if [ ! -x "$VERUS_DIR/verus" ]; then
  mkdir -p "$(dirname "$VERUS_DIR")"
  curl -sSL -o "$(dirname "$VERUS_DIR")/verus.zip" \
    "https://github.com/verus-lang/verus/releases/download/release/$VERSION/verus-$VERSION-x86-linux.zip"
  unzip -qo "$(dirname "$VERUS_DIR")/verus.zip" -d "$(dirname "$VERUS_DIR")"
  rustup toolchain install 1.100.0 --profile minimal >/dev/null
fi
"$VERUS_DIR/verus" --crate-type=lib src/lib.rs 2>&1 | grep -E "^error|verification results" ; [ "${PIPESTATUS[0]}" = 0 ]
# Drift guard: the model mirrors slots::pick_compatible. If production
# changes, re-port the model and update the recorded hash.
actual=$(sed -n '/^fn pick_compatible(/,/^}/p' ../../src/slots.rs | sha256sum | cut -c1-16)
expected=$(cat pick_compatible.sha)
if [ "$actual" != "$expected" ]; then
  echo "DRIFT: src/slots.rs pick_compatible changed ($actual != $expected); update src/slot_pick.rs" >&2
  exit 2
fi
echo "model in sync with src/slots.rs pick_compatible ($actual)"
