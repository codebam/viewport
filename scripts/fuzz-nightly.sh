#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Bounded, self-hosted fuzz nightly: build every cargo-fuzz target once,
# then run each for a caller-supplied time budget and report one summary
# line per target. The nixos timers invoke this script; scheduling lives
# in the nixos repo, everything here is the contract they call.
#
# Why bounded and self-hosted: a nightly that can run forever (or that
# only runs on a developer's laptop) is neither. Each target gets
# -max_total_time=<budget> (default 300s), a 10s per-input timeout and a
# 2048 MB RSS cap, so a wedged input fails the run instead of stalling
# the machine. A flock guard keeps two overlapping invocations (timer +
# manual run) from corrupting the shared corpus directories. The script
# never commits anything: crash artifacts stay under
# fuzz/artifacts/<target>/, corpus growth stays untracked under
# fuzz/corpus/<target>/ (see fuzz/.gitignore), and `git add` is never run.
#
# Runs inside `nix develop .#asan` with cargo-fuzz from nixpkgs, exactly
# as fuzz/README.md documents; invoke the bare script and it enters that
# shell itself. CARGO_TARGET_DIR is inherited untouched (cargo's per-checkout
# target/ by default).
#
# Exit codes: 0 = every selected target ran clean; 1 = a target crashed,
# timed out, or failed to build; 2 = usage error, missing toolchain, or
# another instance already holds the lock.
#
# See fuzz/README.md for budgets and corpus/artifact handling.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
SCRIPT_PATH="$SCRIPT_DIR/$(basename "${BASH_SOURCE[0]}")"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd -P)"

ALL_TARGETS=(icc-lut icc-vcgt ipc-request)

usage() {
  cat <<'EOF'
Usage: scripts/fuzz-nightly.sh [--seconds N] [--only TARGET] [--keep-going]

Bounded nightly fuzz run for icc-lut, icc-vcgt and ipc-request.
Builds all targets first (inside `nix develop .#asan`), then runs each
with -max_total_time=<budget> -timeout=10 -rss_limit_mb=2048 against the
checked-in seeds in fuzz/corpus/<target>/.

Options:
  --seconds N     Per-target time budget in seconds (default: 300).
  --only TARGET   Run only TARGET (icc-lut, icc-vcgt or ipc-request).
                  Builds only that target.
  --keep-going    Run remaining targets after a failure (default: stop
                  at the first failing target).
  -h, --help      Show this help and exit.

Output: one summary line per target run, plus libFuzzer's own log:
  fuzz-nightly: target=<name> execs=<n|unknown> crashes=<n> status=<ok|fail> budget_seconds=<n>

Crash artifacts are left under fuzz/artifacts/<target>/ (gitignored);
never copied into fuzz/corpus/. Corpus growth from a run is left
untracked; this script never runs `git add`.

Exit codes: 0 clean; 1 crash/timeout/run failure or build failure;
2 usage error, missing toolchain, or lock held by another instance.

Examples:
  scripts/fuzz-nightly.sh
  scripts/fuzz-nightly.sh --seconds 120
  scripts/fuzz-nightly.sh --seconds 5 --only ipc-request
EOF
}

# Parse first (into INNER_ARGS), then re-exec inside the shell with the
# canonical flags. Forwarding "$@" verbatim would re-parse `--seconds 5`
# as budget "5", but `VAR=1 bash script --seconds=5` is what we want:
# the inner run must see a normalized, equivalent command line.
BUDGET_SECONDS=300
ONLY_TARGET=""
KEEP_GOING=0
INNER_ARGS=()

while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --seconds)
      if [ "$#" -lt 2 ]; then
        echo "fuzz-nightly: --seconds needs a value" >&2
        exit 2
      fi
      BUDGET_SECONDS="$2"
      shift 2
      ;;
    --seconds=*)
      BUDGET_SECONDS="${1#--seconds=}"
      shift
      ;;
    --only)
      if [ "$#" -lt 2 ]; then
        echo "fuzz-nightly: --only needs a value" >&2
        exit 2
      fi
      ONLY_TARGET="$2"
      shift 2
      ;;
    --only=*)
      ONLY_TARGET="${1#--only=}"
      shift
      ;;
    --keep-going)
      KEEP_GOING=1
      shift
      ;;
    *)
      echo "fuzz-nightly: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$BUDGET_SECONDS" in
  ''|*[!0-9]*)
    echo "fuzz-nightly: --seconds must be a positive integer, got: $BUDGET_SECONDS" >&2
    exit 2
    ;;
esac
if [ "$BUDGET_SECONDS" -lt 1 ]; then
  echo "fuzz-nightly: --seconds must be >= 1, got: $BUDGET_SECONDS" >&2
  exit 2
fi

if [ -n "$ONLY_TARGET" ]; then
  valid=0
  for t in "${ALL_TARGETS[@]}"; do
    if [ "$t" = "$ONLY_TARGET" ]; then
      valid=1
    fi
  done
  if [ "$valid" -ne 1 ]; then
    echo "fuzz-nightly: --only must be one of: ${ALL_TARGETS[*]} (got: $ONLY_TARGET)" >&2
    exit 2
  fi
  SELECTED_TARGETS=("$ONLY_TARGET")
  INNER_ARGS+=("--only=$ONLY_TARGET")
else
  SELECTED_TARGETS=("${ALL_TARGETS[@]}")
fi
INNER_ARGS+=("--seconds=$BUDGET_SECONDS")
if [ "$KEEP_GOING" -eq 1 ]; then
  INNER_ARGS+=("--keep-going")
fi

# Enter the asan shell (nightly + sanitizer runtime) with cargo-fuzz from
# nixpkgs, the exact invocation fuzz/README.md documents. Re-exec once;
# VIEWPORT_FUZZ_NIGHTLY_IN_SHELL marks the inner run. A caller already
# inside `nix develop .#asan` simply re-enters once, which is harmless.
if [ "${VIEWPORT_FUZZ_NIGHTLY_IN_SHELL:-}" != "1" ]; then
  if ! command -v nix >/dev/null 2>&1; then
    echo "fuzz-nightly: nix is required but not on PATH" >&2
    echo "fuzz-nightly: run inside 'nix develop .#asan' and set VIEWPORT_FUZZ_NIGHTLY_IN_SHELL=1, or install nix" >&2
    exit 2
  fi
  exec nix develop "$REPO_ROOT#asan" --command nix shell nixpkgs#cargo-fuzz --command \
    env VIEWPORT_FUZZ_NIGHTLY_IN_SHELL=1 bash "$SCRIPT_PATH" "${INNER_ARGS[@]}"
fi

if ! command -v cargo-fuzz >/dev/null 2>&1; then
  echo "fuzz-nightly: cargo-fuzz is not on PATH inside the asan shell" >&2
  exit 2
fi
if ! command -v flock >/dev/null 2>&1; then
  echo "fuzz-nightly: flock is required for the single-instance guard but is not on PATH" >&2
  exit 2
fi

# Single-instance guard, keyed to this checkout so a worktree and the
# main checkout (different corpus dirs) do not block each other, while
# two runs against the same checkout cannot corrupt the shared corpus.
LOCK_DIR="${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}"
LOCK_KEY="$(printf '%s' "$REPO_ROOT" | tr '/.' '__')"
LOCK_FILE="$LOCK_DIR/viewport-fuzz-nightly-$LOCK_KEY.lock"
# shellcheck disable=SC2093 # fd 9 is held for the life of the script on purpose
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
  echo "fuzz-nightly: another instance is already running for $REPO_ROOT (lock: $LOCK_FILE)" >&2
  exit 2
fi

cd "$REPO_ROOT"
echo "fuzz-nightly: building fuzz target(s): ${SELECTED_TARGETS[*]}"
if [ -n "$ONLY_TARGET" ]; then
  if ! cargo fuzz build --fuzz-dir fuzz "$ONLY_TARGET"; then
    echo "fuzz-nightly: build failed for $ONLY_TARGET" >&2
    exit 1
  fi
else
  if ! cargo fuzz build --fuzz-dir fuzz; then
    echo "fuzz-nightly: build failed" >&2
    exit 1
  fi
fi

overall_rc=0
for target in "${SELECTED_TARGETS[@]}"; do
  artifact_dir="$REPO_ROOT/fuzz/artifacts/$target"
  mkdir -p "$artifact_dir"
  log_file="$(mktemp "${TMPDIR:-/tmp}/viewport-fuzz-nightly.XXXXXX.log")"

  echo "fuzz-nightly: running $target (budget ${BUDGET_SECONDS}s, timeout 10s, rss 2048MB)"
  rc=0
  set +e
  cargo fuzz run --fuzz-dir "$REPO_ROOT/fuzz" "$target" -- \
    "-max_total_time=$BUDGET_SECONDS" -timeout=10 -rss_limit_mb=2048 \
    "-artifact_prefix=$artifact_dir/" 2>&1 | tee "$log_file"
  rc="${PIPESTATUS[0]}"
  set -e

  crashes=0
  for artifact in "$artifact_dir"/crash-* "$artifact_dir"/timeout-* \
                  "$artifact_dir"/oom-* "$artifact_dir"/leak-*; do
    if [ -e "$artifact" ]; then
      crashes=$((crashes + 1))
    fi
  done

  execs="$(grep -Eo 'Done [0-9]+ runs|stat::number_of_executed_units:[[:space:]]*[0-9]+' "$log_file" \
    | tail -n 1 | grep -Eo '[0-9]+' || true)"
  if [ -z "$execs" ]; then
    execs="unknown"
  fi

  if [ "$rc" -eq 0 ]; then
    status="ok"
  else
    status="fail"
  fi
  echo "fuzz-nightly: target=$target execs=$execs crashes=$crashes status=$status budget_seconds=$BUDGET_SECONDS"
  rm -f "$log_file"

  if [ "$rc" -ne 0 ]; then
    overall_rc=1
    if [ "$KEEP_GOING" -ne 1 ]; then
      echo "fuzz-nightly: stopping at first failure ($target); pass --keep-going to run the rest" >&2
      break
    fi
  fi
done

if [ "$overall_rc" -ne 0 ]; then
  echo "fuzz-nightly: FAIL" >&2
  exit 1
fi
echo "fuzz-nightly: PASS"
exit 0
