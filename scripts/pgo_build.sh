#!/usr/bin/env bash
# closure-rs: profile-guided (PGO) release build of the closure-rs CLI.
#
#   scripts/pgo_build.sh --training DIR [--target TRIPLE] [--bolt]
#
#  1. builds closure-rs instrumented (-Cprofile-generate) in <target dir>/pgo-instrumented/;
#  2. runs it, from the repository root, on every DIR/*.args file: one compiler flag per line,
#     paths relative to the repository root (`scripts/run_bench.py --job REGEX --write-args DIR`
#     writes them for the benchmark projects of bench/projects.json); every run must succeed;
#  3. merges the profiles with llvm-profdata: $LLVM_PROFDATA, or the toolchain's own (rustup
#     component llvm-tools);
#  4. builds the release binary with the merged profile (-Cprofile-use), where
#     `cargo build --release --locked --bin closure-rs [--target TRIPLE]` puts it;
#  5. with --bolt (Linux x64 only), lays that binary's machine code out again with LLVM BOLT: the
#     training runs of a BOLT-instrumented copy count its branches, and the blocks and functions
#     that run together are put next to each other. The tools come from $BOLT_BIN (a directory
#     with llvm-bolt and merge-fdata; default: PATH) and $BOLT_RT (libbolt_rt_instr.a; default:
#     next to them, ../lib). Needs BOLT 22 (Ubuntu 26.04: bolt-22, libbolt-22-dev).
#
# The profile changes how fast the compiler runs, never what it writes (crates/DESIGN.md,
# "Performance divergences"): on the benchmark bundles the profile-guided binary takes about 8%
# less CPU time; --bolt takes about 5% off the rest.
# Exit code: 0 = built with the profile; non-zero = a step failed (the caller may build without).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

TRAINING="" TARGET="" BOLT=""
while [ $# -gt 0 ]; do
  case "$1" in
    --training) TRAINING="$2"; shift 2 ;;
    --target) TARGET="$2"; shift 2 ;;
    --bolt) BOLT=1; shift ;;
    *) echo "pgo_build.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
[ -n "$TRAINING" ] || { echo "pgo_build.sh: --training DIR is required" >&2; exit 2; }
shopt -s nullglob
ARGS_FILES=("$TRAINING"/*.args)
[ ${#ARGS_FILES[@]} -gt 0 ] || { echo "pgo_build.sh: no .args file in $TRAINING" >&2; exit 2; }

HOST="$(rustc -vV | sed -n 's/^host: //p')"
EXE=""
case "${TARGET:-$HOST}" in *windows*) EXE=".exe" ;; esac
# rustc on Windows needs native paths; Git Bash's cygpath converts them (D:/a/... form).
native() { if command -v cygpath >/dev/null 2>&1; then cygpath -m "$1"; else printf '%s' "$1"; fi; }
SYSROOT="$(rustc --print sysroot)"
if command -v cygpath >/dev/null 2>&1; then SYSROOT="$(cygpath -u "$SYSROOT")"; fi
PROFDATA="${LLVM_PROFDATA:-$SYSROOT/lib/rustlib/$HOST/bin/llvm-profdata$EXE}"
[ -x "$PROFDATA" ] || { echo "pgo_build.sh: llvm-profdata not found at $PROFDATA (rustup component add llvm-tools)" >&2; exit 2; }

if [ -n "$BOLT" ]; then
  # On arm64 a static musl binary has no dynamic section, and BOLT 22 cannot start its runtime there.
  case "${TARGET:-$HOST}" in x86_64-*linux*) ;; *) echo "pgo_build.sh: --bolt is for Linux x64 only" >&2; exit 2 ;; esac
  LLVM_BOLT="$(command -v "${BOLT_BIN:+$BOLT_BIN/}llvm-bolt")" || { echo "pgo_build.sh: --bolt: llvm-bolt not found (BOLT_BIN)" >&2; exit 2; }
  MERGE_FDATA="$(command -v "${BOLT_BIN:+$BOLT_BIN/}merge-fdata")" || { echo "pgo_build.sh: --bolt: merge-fdata not found (BOLT_BIN)" >&2; exit 2; }
  BOLT_RT="${BOLT_RT:-$(dirname "$(readlink -f "$LLVM_BOLT")")/../lib/libbolt_rt_instr.a}"
  [ -f "$BOLT_RT" ] || { echo "pgo_build.sh: --bolt: $BOLT_RT not found (BOLT_RT)" >&2; exit 2; }
fi

TARGET_ROOT="${CARGO_TARGET_DIR:-$ROOT/target}"
PGO="$TARGET_ROOT/pgo"
rm -rf "$PGO" && mkdir -p "$PGO/raw" "$PGO/build-scripts" build/bench
INSTRUMENTED_DIR="$TARGET_ROOT/pgo-instrumented"
OUT_SUBDIR="release"
[ -z "$TARGET" ] || OUT_SUBDIR="$TARGET/release"
TARGET_FLAG=()
[ -z "$TARGET" ] || TARGET_FLAG=(--target "$TARGET")
# (expanded as ${TARGET_FLAG[@]+"${TARGET_FLAG[@]}"}: bash 3.2, macOS' /bin/bash, takes an empty array
# for an unset variable under set -u)
BASE_RUSTFLAGS="${RUSTFLAGS:-}"

echo "== pgo_build: instrumented build"
# Build scripts of a native build are instrumented too; their profiles go elsewhere.
RUSTFLAGS="$BASE_RUSTFLAGS -Cprofile-generate=$(native "$PGO/build-scripts")" \
  CARGO_TARGET_DIR="$INSTRUMENTED_DIR" \
  cargo build --release --locked --bin closure-rs ${TARGET_FLAG[@]+"${TARGET_FLAG[@]}"}
INSTRUMENTED="$INSTRUMENTED_DIR/$OUT_SUBDIR/closure-rs$EXE"

echo "== pgo_build: training (${#ARGS_FILES[@]} compiles)"
for f in "${ARGS_FILES[@]}"; do
  # --flagfile: a project's input list can exceed the length of a Windows command line.
  if ! LLVM_PROFILE_FILE="$(native "$PGO/raw")/closure-rs-%p-%m.profraw" \
      "$INSTRUMENTED" --flagfile="$(native "$f")" > /dev/null 2> "$PGO/stderr.txt" < /dev/null; then
    echo "pgo_build.sh: training compile failed: $f" >&2
    tail -n 20 "$PGO/stderr.txt" >&2
    exit 1
  fi
  echo "   $(basename "$f")"
done

echo "== pgo_build: merging the profiles"
"$PROFDATA" merge -o "$(native "$PGO/closure-rs.profdata")" "$(native "$PGO/raw")"

echo "== pgo_build: profile-guided build"
# BOLT moves functions, for which it needs the linker's relocations. The space between functions
# aligned to 64 bytes (2^6) lets its new code, which is up to 0.1% longer, fit where this one is.
RUSTFLAGS="$BASE_RUSTFLAGS -Cprofile-use=$(native "$PGO/closure-rs.profdata")${BOLT:+ -Clink-arg=-Wl,--emit-relocs -Cllvm-args=-align-all-functions=6}" \
  cargo build --release --locked --bin closure-rs ${TARGET_FLAG[@]+"${TARGET_FLAG[@]}"}

if [ -n "$BOLT" ]; then
  BUILT="$TARGET_ROOT/$OUT_SUBDIR/closure-rs"
  INPUT="$PGO/closure-rs.input"
  cp "$BUILT" "$INPUT"
  mkdir -p "$PGO/bolt"

  echo "== pgo_build: BOLT-instrumented binary"
  # A static binary has neither a program interpreter nor a C library that reads the DT_INIT and
  # DT_FINI entries BOLT changes: the runtime is started from .init_array, and the process it forks
  # writes the counts (every second, and once more when the compiler has ended).
  "$LLVM_BOLT" "$INPUT" -o "$PGO/closure-rs.bolt-instrumented" -instrument \
    -runtime-instrumentation-lib="$BOLT_RT" -runtime-lib-init-hook=init_array \
    -instrumentation-file="$PGO/bolt.fdata" -instrumentation-sleep-time=1 \
    -instrumentation-no-counters-clear > "$PGO/bolt-instrument.txt" 2>&1 \
    || { tail -n 20 "$PGO/bolt-instrument.txt" >&2; exit 1; }

  echo "== pgo_build: BOLT training (${#ARGS_FILES[@]} compiles)"
  for f in "${ARGS_FILES[@]}"; do
    rm -f "$PGO/bolt.fdata"
    if ! "$PGO/closure-rs.bolt-instrumented" --flagfile="$f" > /dev/null 2> "$PGO/stderr.txt" < /dev/null; then
      echo "pgo_build.sh: BOLT training compile failed: $f" >&2
      tail -n 20 "$PGO/stderr.txt" >&2
      exit 1
    fi
    for _ in $(seq 600); do
      pgrep -f "^$PGO/closure-rs.bolt-instrumented" > /dev/null || break
      sleep 0.1
    done
    [ -s "$PGO/bolt.fdata" ] || { echo "pgo_build.sh: no BOLT profile written for $f" >&2; exit 1; }
    mv "$PGO/bolt.fdata" "$PGO/bolt/$(basename "$f" .args).fdata"
    echo "   $(basename "$f")"
  done
  "$MERGE_FDATA" "$PGO/bolt"/*.fdata > "$PGO/closure-rs.fdata" 2> "$PGO/stderr.txt" \
    || { tail -n 20 "$PGO/stderr.txt" >&2; exit 1; }

  echo "== pgo_build: BOLT layout"
  # The new code takes the place of the old. It fits only with functions aligned to 16 bytes and
  # pages of 4 KiB; when it does not, BOLT says so and keeps both, which adds 20 MB to the file.
  "$LLVM_BOLT" "$INPUT" -o "$PGO/closure-rs.bolted" -data="$PGO/closure-rs.fdata" \
    -reorder-blocks=ext-tsp -reorder-functions=cdsort -split-functions -split-all-cold -split-eh \
    -icf=safe -use-gnu-stack -use-old-text -align-functions=16 -align-text=4096 -no-huge-pages \
    > "$PGO/bolt-layout.txt" 2>&1 \
    || { tail -n 20 "$PGO/bolt-layout.txt" >&2; exit 1; }
  grep -E "non-empty execution profile|modified layout|use-old-text" "$PGO/bolt-layout.txt" || true
  # Replaced, not written in place: cargo hard-links this file to target/.../deps.
  rm -f "$BUILT"
  cp "$PGO/closure-rs.bolted" "$BUILT"
fi
echo "== pgo_build: done ($TARGET_ROOT/$OUT_SUBDIR/closure-rs$EXE)"
