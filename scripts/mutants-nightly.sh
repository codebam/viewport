#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Bounded, self-hosted mutants nightly: run cargo-mutants over exactly
# the two surfaces the pilot proved (crates/viewport-ipc geometry.rs,
# and request.rs filtered to decode_view_layout | config_value_error),
# then print found/caught/missed/unviable counts per scope. The nixos
# timers invoke this script; scheduling lives in the nixos repo,
# everything here is the contract they call.
#
# Why bounded and self-hosted: mutation testing against the whole
# workspace would take hours and fights the shared CARGO_TARGET_DIR
# lock used by every other build on this machine. The pilot scopes are
# small (10 + 20 mutants), so a nightly-sized timeout budget covers
# them with room to spare and yields to day builds instead of starving
# them. A flock guard keeps two overlapping invocations (timer +
# manual) from racing the same output dir. Output defaults to
# mutants.out/nightly (untracked, never committed); this script never
# runs `cargo clean`, never touches CARGO_TARGET_DIR, and never runs
# `git add`.
#
# ViewLayout::resolve is deliberately NOT a scope here: the pilot pass
# over it (10 mutants, 9 caught, 1 unviable, 0 missed) already pinned
# everything it found, and re-running it nightly would only re-prove a
# clean surface. decode_view_layout + config_value_error stay because
# they are the hand-written fast path and the config depth bound, where
# a survivor is a real parser-acceptance bug, not a missed assert.
#
# Runs inside `nix develop .#rust` (cargo-mutants 27.1.0 there); invoke
# the bare script and it enters that shell itself.
#
# Exit codes: 0 = every scope completed (survivors allowed, they are
# the report, not a gate; --strict turns survivors into exit 1);
# 1 = a scope could not run (harness/toolchain failure) or, with
# --strict, survivors were found; 2 = usage error, missing toolchain,
# or another instance already holds the lock.
#
# See fuzz/README.md ("Nightly mutants runner") for the scopes.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
SCRIPT_PATH="$SCRIPT_DIR/$(basename "${BASH_SOURCE[0]}")"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd -P)"

usage() {
  cat <<'EOF'
Usage: scripts/mutants-nightly.sh [--timeout N] [--output DIR] [--strict]

Bounded nightly mutation run, scoped to the pilot-proved surfaces in
crates/viewport-ipc:
  1. geometry.rs (whole file)
  2. request.rs filtered to decode_view_layout|config_value_error

Runs cargo-mutants inside `nix develop .#rust` with --timeout 60 per
mutant by default and --no-shuffle for reproducibility. Output goes to
mutants.out/nightly by default (untracked; never committed).

Options:
  --timeout N   Per-mutant timeout in seconds (default: 60).
  --output DIR  Output directory (default: mutants.out/nightly,
                relative to the repo root; absolute paths honoured).
  --strict      Exit 1 if any scope reports missed survivors
                (default: survivors are the report, exit 0).
  -h, --help    Show this help and exit.

Output: one counts line per scope:
  mutants-nightly: scope=<name> found=<n> caught=<n> missed=<n> unviable=<n>

Exit codes: 0 every scope completed (survivors allowed unless
--strict); 1 harness/toolchain failure or (--strict) survivors;
2 usage error, missing toolchain, or lock held by another instance.

Examples:
  scripts/mutants-nightly.sh
  scripts/mutants-nightly.sh --timeout 10
  scripts/mutants-nightly.sh --output mutants.out/manual --strict
EOF
}

TIMEOUT_SECONDS=60
OUTPUT_DIR="mutants.out/nightly"
STRICT=0
INNER_ARGS=()

while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --timeout)
      if [ "$#" -lt 2 ]; then
        echo "mutants-nightly: --timeout needs a value" >&2
        exit 2
      fi
      TIMEOUT_SECONDS="$2"
      shift 2
      ;;
    --timeout=*)
      TIMEOUT_SECONDS="${1#--timeout=}"
      shift
      ;;
    --output)
      if [ "$#" -lt 2 ]; then
        echo "mutants-nightly: --output needs a value" >&2
        exit 2
      fi
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --output=*)
      OUTPUT_DIR="${1#--output=}"
      shift
      ;;
    --strict)
      STRICT=1
      shift
      ;;
    *)
      echo "mutants-nightly: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$TIMEOUT_SECONDS" in
  ''|*[!0-9]*)
    echo "mutants-nightly: --timeout must be a positive integer, got: $TIMEOUT_SECONDS" >&2
    exit 2
    ;;
esac
if [ "$TIMEOUT_SECONDS" -lt 1 ]; then
  echo "mutants-nightly: --timeout must be >= 1, got: $TIMEOUT_SECONDS" >&2
  exit 2
fi
if [ -z "$OUTPUT_DIR" ]; then
  echo "mutants-nightly: --output must not be empty" >&2
  exit 2
fi
INNER_ARGS+=("--timeout=$TIMEOUT_SECONDS" "--output=$OUTPUT_DIR")
if [ "$STRICT" -eq 1 ]; then
  INNER_ARGS+=("--strict")
fi

# Enter the rust shell (cargo-mutants 27.1.0). Re-exec once;
# VIEWPORT_MUTANTS_NIGHTLY_IN_SHELL marks the inner run. A caller
# already inside `nix develop .#rust` simply re-enters once.
if [ "${VIEWPORT_MUTANTS_NIGHTLY_IN_SHELL:-}" != "1" ]; then
  if ! command -v nix >/dev/null 2>&1; then
    echo "mutants-nightly: nix is required but not on PATH" >&2
    echo "mutants-nightly: run inside 'nix develop .#rust' and set VIEWPORT_MUTANTS_NIGHTLY_IN_SHELL=1, or install nix" >&2
    exit 2
  fi
  exec nix develop "$REPO_ROOT#rust" --command \
    env VIEWPORT_MUTANTS_NIGHTLY_IN_SHELL=1 bash "$SCRIPT_PATH" "${INNER_ARGS[@]}"
fi

if ! command -v cargo-mutants >/dev/null 2>&1; then
  echo "mutants-nightly: cargo-mutants is not on PATH inside the rust shell" >&2
  exit 2
fi
if ! command -v flock >/dev/null 2>&1; then
  echo "mutants-nightly: flock is required for the single-instance guard but is not on PATH" >&2
  exit 2
fi

# Single-instance guard, keyed to this checkout + output dir so two
# runs writing different reports can still proceed independently.
LOCK_DIR="${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}"
case "$OUTPUT_DIR" in
  /*) OUTPUT_ABS="$OUTPUT_DIR" ;;
  *)  OUTPUT_ABS="$REPO_ROOT/$OUTPUT_DIR" ;;
esac
LOCK_KEY="$(printf '%s|%s' "$REPO_ROOT" "$OUTPUT_ABS" | tr '/.' '__')"
LOCK_FILE="$LOCK_DIR/viewport-mutants-nightly-$LOCK_KEY.lock"
# shellcheck disable=SC2093 # fd 9 is held for the life of the script on purpose
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
  echo "mutants-nightly: another instance is already running for $REPO_ROOT ($OUTPUT_ABS)" >&2
  echo "mutants-nightly: lock: $LOCK_FILE" >&2
  exit 2
fi

cd "$REPO_ROOT"

# scope_name, relative --file glob, --re filter (empty = none)
run_scope() {
  local name="$1" file="$2" re="$3" dir="$4" log_file rc
  mkdir -p "$dir"
  log_file="$(mktemp "${TMPDIR:-/tmp}/viewport-mutants-nightly.XXXXXX.log")"
  echo "mutants-nightly: scope=$name (file=$file${re:+ re=}$re timeout=${TIMEOUT_SECONDS}s)"
  rc=0
  set +e
  if [ -n "$re" ]; then
    cargo mutants -p viewport-ipc --file "$file" --re "$re" \
      --timeout "$TIMEOUT_SECONDS" --no-shuffle \
      --output "$dir" 2>&1 | tee "$log_file"
  else
    cargo mutants -p viewport-ipc --file "$file" \
      --timeout "$TIMEOUT_SECONDS" --no-shuffle \
      --output "$dir" 2>&1 | tee "$log_file"
  fi
  rc="${PIPESTATUS[0]}"
  set -e

  # cargo-mutants 27.1.0 exit codes: 0 = all mutants caught, 2 = some
  # mutants missed (survivors), 3 = some mutants unviable. 2 and 3 are
  # the report, not harness failures; anything else means it could not
  # run. Counts: found = caught+missed+unviable+timeout lines in the
  # --output tree's *.txt phase files; a missed survivor absent there
  # but implied by rc=2 falls back to found-caught-unviable. Log-line
  # greps ("N mutants tested", "N caught", ...) are the last resort.
  local caught="" missed="" unviable="" timeouts=""
  local outcomes_dir="$dir/mutants.out"
  if [ -d "$outcomes_dir" ]; then
    if [ -f "$outcomes_dir/caught.txt" ]; then
      caught="$(grep -c . "$outcomes_dir/caught.txt" || true)"
    fi
    if [ -f "$outcomes_dir/missed.txt" ]; then
      missed="$(grep -c . "$outcomes_dir/missed.txt" || true)"
    fi
    if [ -f "$outcomes_dir/unviable.txt" ]; then
      unviable="$(grep -c . "$outcomes_dir/unviable.txt" || true)"
    fi
    if [ -f "$outcomes_dir/timeout.txt" ]; then
      timeouts="$(grep -c . "$outcomes_dir/timeout.txt" || true)"
    fi
  fi
  if [ -z "$caught" ]; then
    caught="$(grep -Eo '[0-9]+ caught' "$log_file" | tail -n 1 | grep -Eo '^[0-9]+' || true)"
  fi
  if [ -z "$unviable" ]; then
    unviable="$(grep -Eo '[0-9]+ unviable' "$log_file" | tail -n 1 | grep -Eo '^[0-9]+' || true)"
  fi
  timeouts="${timeouts:-0}"
  caught="${caught:-unknown}"
  unviable="${unviable:-unknown}"
  if [ -n "$missed" ]; then
    :
  elif [ "$rc" -eq 2 ] && [ "$caught" != "unknown" ] && [ "$unviable" != "unknown" ]; then
    local found_from_log
    found_from_log="$(grep -Eo '[0-9]+ mutants tested' "$log_file" | tail -n 1 | grep -Eo '^[0-9]+' || true)"
    if [ -n "$found_from_log" ]; then
      missed=$((found_from_log - caught - unviable - timeouts))
      if [ "$missed" -lt 0 ]; then
        missed=0
      fi
    else
      missed="unknown"
    fi
  else
    missed="$(grep -Eo '[0-9]+ missed' "$log_file" | tail -n 1 | grep -Eo '^[0-9]+' || true)"
    missed="${missed:-unknown}"
  fi
  local found=""
  if [ "$caught" != "unknown" ] && [ "$missed" != "unknown" ] && [ "$unviable" != "unknown" ]; then
    found=$((caught + missed + unviable + timeouts))
  else
    found="$(grep -Eo '[0-9]+ mutants tested' "$log_file" | tail -n 1 | grep -Eo '^[0-9]+' || true)"
    found="${found:-unknown}"
  fi

  echo "mutants-nightly: scope=$name found=$found caught=$caught missed=$missed unviable=$unviable rc=$rc"
  rm -f "$log_file"

  if [ "$rc" -ne 0 ] && [ "$rc" -ne 2 ] && [ "$rc" -ne 3 ]; then
    return 1
  fi
  if [ "$STRICT" -eq 1 ] && [ "$missed" != "unknown" ] && [ "$missed" -gt 0 ] 2>/dev/null; then
    return 1
  fi
  return 0
}

overall_rc=0
if ! run_scope "geometry" "crates/viewport-ipc/src/geometry.rs" "" "$OUTPUT_ABS/geometry"; then
  echo "mutants-nightly: scope geometry could not complete (or --strict survivors)" >&2
  overall_rc=1
fi
if ! run_scope "request-decode-config" "crates/viewport-ipc/src/request.rs" \
    'decode_view_layout|config_value_error' "$OUTPUT_ABS/request-decode-config"; then
  echo "mutants-nightly: scope request-decode-config could not complete (or --strict survivors)" >&2
  overall_rc=1
fi

if [ "$overall_rc" -ne 0 ]; then
  echo "mutants-nightly: FAIL" >&2
  exit 1
fi
echo "mutants-nightly: PASS (output: $OUTPUT_ABS)"
exit 0
