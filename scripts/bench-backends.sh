#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The same benchmark, once per shell backend.
#
#   ./scripts/bench-backends.sh                  # every implemented backend
#   ./scripts/bench-backends.sh --only chromium  # one of them
#   ./scripts/bench-backends.sh --runs 5         # anything else goes through
#
# What this measures that `bench-drm.sh` on its own does not: the compositor is
# the same binary three times over and only the engine drawing the desktop
# changes, so the difference between the three runs is the engine and the
# architecture around it — in-process against out-of-process, WebKit against
# Blink — and nothing else.
#
# Each backend is a *package*, not a flag. The packaged wrapper is what names
# the engine (`VIEWPORT_SHELL_BACKEND`) and puts the right shell program in
# bin/ beside the compositor, so pointing `--viewport` at each in turn is the
# only honest way to run this: a `--shell-backend=chromium` against the wpe
# package would go looking for a program that is not installed.
#
# Runs have to be on a TTY, for the reason docs/benchmarks.md gives: a nested
# run is paced by the host compositor, so only its CPU and memory columns mean
# anything. `bench-drm.sh` refuses if there is no VT, which is the check that
# matters here too.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

# The seat this is actually sitting at.
#
# `bench-drm.sh` refuses without `XDG_VTNR`, and libseat needs `XDG_SESSION_ID`
# to name a session that is *current* — a tmux started under an older session
# carries that session's id, and taking DRM master then fails with "Operation
# not permitted" on card1, which reads as a permissions problem and is not one.
# Both are derived here rather than assumed, so this works from a shell that
# was not started by the login on this VT.
if [ -z "${XDG_VTNR:-}" ] || [ -z "${XDG_SESSION_ID:-}" ]; then
    # What the seat itself says, rather than a scan of session states: the
    # answer changes as VTs are switched, and "the session that is active on
    # seat0" is exactly the one libseat will let take DRM master.
    session=$(loginctl show-seat seat0 -p ActiveSession --value 2>/dev/null || true)
    if [ -n "$session" ]; then
        vt=$(loginctl show-session "$session" -p VTNr --value 2>/dev/null || true)
        if [ -z "$vt" ]; then
            echo "could not read VTNr for session $session; switch to a TTY and log in" >&2
            exit 1
        fi
        export XDG_SESSION_ID=$session XDG_VTNR=$vt
        echo "using session $session on tty$vt" >&2
    else
        echo "no active session on seat0; switch to a TTY and log in" >&2
        exit 1
    fi
fi

# Every backend with a package. `servo` — the embedded Servo shell — has none
# on purpose, because packaging it would package a Servo build; measure it by
# building it by hand and pointing bench-drm.sh at the result.
backends=(wpe webkitgtk chromium cef servoshell)
passthrough=()
stamp=$(date +%Y%m%d-%H%M%S)
outroot="$here/bench-results/backends-$stamp"

while [ $# -gt 0 ]; do
    case "$1" in
        --only)
            [ $# -ge 2 ] || { echo "--only needs an argument" >&2; exit 2; }
            backends=("$2"); shift 2 ;;
        --out)
            [ $# -ge 2 ] || { echo "--out needs an argument" >&2; exit 2; }
            outroot=$2; shift 2 ;;
        *) passthrough+=("$1"); shift ;;
    esac
done

# Built before anything is measured, and all of them, so that a build failure
# in the third does not land after two runs have already had the machine to
# themselves. `.#wpe` is the one that can take hours — it is the backend whose
# engine is compiled from source — and finding that out first is the point.
declare -A binary
for backend in "${backends[@]}"; do
    # Loud, because this is where a first run spends its first few minutes and
    # a silent terminal is indistinguishable from a hung one.
    echo "building .#$backend (nothing is on screen until every build is done)..." >&2
    # Only stdout is captured, and stdout carries nothing but the out paths:
    # --print-build-logs and every warning go to stderr, which command
    # substitution leaves on the terminal. Merging 2>&1 into the pipe (the
    # old `| tee /dev/stderr | tail -1`) let a trailing warning or log line
    # be taken for the store path.
    path=$(nix build "$here#$backend" --no-link --print-out-paths --print-build-logs \
        | tail -1)
    binary[$backend]=$path/bin/viewport
    [ -x "${binary[$backend]}" ] || {
        echo "no viewport binary in $path" >&2
        exit 1
    }
done

mkdir -p "$outroot"
for backend in "${backends[@]}"; do
    out=$outroot/$backend
    echo >&2
    echo "=== $backend ===" >&2
    echo "    ${binary[$backend]}" >&2
    # `--only viewport`: sway and niri do not have a shell backend, and running
    # them three times would measure the same thing three times.
    "$here/scripts/bench-drm.sh" \
        --only viewport \
        --viewport "${binary[$backend]}" \
        --out "$out" \
        ${passthrough[@]+"${passthrough[@]}"}
done

echo >&2
echo "results under $outroot" >&2
for backend in "${backends[@]}"; do
    summary=$outroot/$backend/summary.md
    [ -f "$summary" ] && {
        echo >&2
        echo "--- $backend ---" >&2
        cat "$summary" >&2
    }
done
