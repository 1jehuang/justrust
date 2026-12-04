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
"$VERUS_DIR/verus" --crate-type=lib --triggers-mode silent src/lib.rs 2>&1 | grep -E "^error|verification results" ; [ "${PIPESTATUS[0]}" = 0 ]
# Drift guard: each model mirrors a production function (drift.txt). If one
# changes, re-port the model and update its recorded hash.
status=0
while read -r file fn expected model; do
  case "$file" in ''|'#'*) continue ;; esac
  actual=$(sed -n "/^\(pub \)\?fn $fn(/,/^}/p" "../../$file" | sha256sum | cut -c1-16)
  if [ "$actual" != "$expected" ]; then
    echo "DRIFT: $file $fn changed ($actual != $expected); update $model" >&2
    status=2
  fi
done < drift.txt
[ $status = 0 ] && echo "models in sync with production ($(grep -vc '^#' drift.txt) functions)"
exit $status
