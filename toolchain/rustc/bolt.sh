#!/usr/bin/env bash
# BOLT-optimize librustc_driver of a PGO build, as upstream's opt-dist does
# for the official toolchain (instrumentation mode, so no `perf` needed).
#
#   ./build-jr.sh pgo-bolt-base   # PGO build linked with -Wl,-q
#   ./bolt.sh                     # instrument, train, optimize
#
# Needs llvm-bolt and merge-fdata (LLVM_BOLT_DIR, default build/bolt/bin).
# Build them once from the in-tree LLVM:
#   cmake -G Ninja src/llvm-project/llvm -DLLVM_ENABLE_PROJECTS=bolt \
#     -DLLVM_TARGETS_TO_BUILD=X86 -DCMAKE_BUILD_TYPE=Release
#   ninja llvm-bolt merge-fdata bolt_rt
# and copy bin/{llvm-bolt,merge-fdata} to build/bolt/bin and
# lib/libbolt_rt_*.a to build/bolt/lib (llvm-bolt finds its instrumentation
# runtime in ../lib).
# LLVM itself comes from Rust CI already BOLT-optimized, so only the driver
# is processed here.
# Output: build/jr/pgo-bolt (JR_STAGE=2: build/jr/pgo-bolt-stage2).
set -euo pipefail
cd "$(dirname "$0")"
root=$PWD
sfx=""; [ "${JR_STAGE:-1}" = 1 ] || sfx=-stage$JR_STAGE
bolt_dir=${LLVM_BOLT_DIR:-$root/build/bolt/bin}
base=$root/build/jr/pgo-bolt-base$sfx
out=$root/build/jr/pgo-bolt$sfx
prof=$root/build/pgo/bolt
[ -x "$bolt_dir/llvm-bolt" ] || { echo "no llvm-bolt in $bolt_dir" >&2; exit 2; }
# Parse the exact final flags before replacing outputs or spending time training.
# LLVM's --version can return success despite printing an invalid-option error.
opt_flags=(-reorder-blocks=ext-tsp -reorder-functions=cdsort -split-functions
  -split-strategy=cdsplit -split-all-cold -jump-tables=move -icf=all
  -update-debug-sections -dyno-stats)
if ! diagnostic=$("$bolt_dir/llvm-bolt" "${opt_flags[@]}" --version 2>&1 >/dev/null) || [[ -n $diagnostic ]]; then
  printf 'incompatible llvm-bolt in %s: %s\n' "$bolt_dir" "$diagnostic" >&2
  exit 2
fi
[ -d "$base" ] || { echo "no $base: run ./build-jr.sh pgo-bolt-base" >&2; exit 2; }

rm -rf "$out" "$prof"
mkdir -p "$prof"
cp -a "$base/." "$out"
driver=$(ls "$out"/lib/librustc_driver-*.so)
orig=$prof/librustc_driver.orig.so
cp "$driver" "$orig"

# JR_BOLT_PROFILE: a YAML profile written by an earlier run (-w below).
# Training an instrumented compiler takes ~1h50m on hosted; a cached
# profile applied with stale matching (block hashes, not raw offsets)
# takes minutes, like the cached PGO profile (JR_PGO_PROFILE).
if [ -n "${JR_BOLT_PROFILE:-}" ] && [ -s "$JR_BOLT_PROFILE" ]; then
  echo "bolt: optimizing with cached profile $JR_BOLT_PROFILE" >&2
  "$bolt_dir/llvm-bolt" "$orig" -data "$JR_BOLT_PROFILE" --infer-stale-profile \
    -o "$driver" "${opt_flags[@]}" 2> "$prof/bolt.log"
  rm -f "$orig"
  echo "bolt: done -> $out/bin/rustc" >&2
  exit 0
fi

echo "bolt: instrumenting $(basename "$driver")" >&2
"$bolt_dir/llvm-bolt" -instrument "$orig" \
  --instrumentation-file="$prof/prof" --instrumentation-file-append-pid \
  -o "$driver"

echo "bolt: training" >&2
JR_TRAIN_ONLY=1 JR_TRAIN_RUSTC=$out/bin/rustc \
  python3 "$root/bolt-coalesce.py" --profiles "$prof" \
  --merge-fdata "$bolt_dir/merge-fdata" -- ./pgo-train.sh

echo "bolt: optimizing" >&2
"$bolt_dir/llvm-bolt" "$orig" -data "$prof/merged.fdata" -o "$driver" \
  "${opt_flags[@]}" -w "$prof/profile.yaml" 2> "$prof/bolt.log"
rm -f "$orig"
echo "bolt: done -> $out/bin/rustc" >&2
