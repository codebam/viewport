#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The shell doing work, once per backend, with every process counted.
#
#   ./scripts/bench-shell.sh                  # every implemented backend
#   ./scripts/bench-shell.sh --only cef
#   ./scripts/bench-shell.sh --seconds 40
#
# `bench-backends.sh` runs the vkcube harness per backend and finds them
# identical, because that harness measures a compositor with a fullscreen
# client over an idle desktop. This one drives the shell — the overview, a
# workspace switch, a resize delta, at four commands a second over the control
# socket — and samples CPU and PSS across the compositor *and* every process it
# started. See scripts/bench-shell.py for why PSS and why the whole tree.
#
# From a TTY, for the same reason as the other one: the shell paints against a
# real output at a real refresh rate, and nested it paints against the host's.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

# See the note in bench-backends.sh: `servo` has no package to build here.
backends=(wpe webkitgtk chromium cef servoshell)
seconds=20
clients=4
runs=3
stamp=$(date +%Y%m%d-%H%M%S)
outroot="$here/bench-results/shell-$stamp"

while [ $# -gt 0 ]; do
    case "$1" in
        --only)
            [ $# -ge 2 ] || { echo "--only needs an argument" >&2; exit 2; }
            backends=("$2"); shift 2 ;;
        --seconds)
            [ $# -ge 2 ] || { echo "--seconds needs an argument" >&2; exit 2; }
            seconds=$2; shift 2 ;;
        --clients)
            [ $# -ge 2 ] || { echo "--clients needs an argument" >&2; exit 2; }
            clients=$2; shift 2 ;;
        --runs)
            [ $# -ge 2 ] || { echo "--runs needs an argument" >&2; exit 2; }
            runs=$2; shift 2 ;;
        --out)
            [ $# -ge 2 ] || { echo "--out needs an argument" >&2; exit 2; }
            outroot=$2; shift 2 ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
done

# The session that is active on the seat, which is the one libseat will let
# take DRM master — see the same block in bench-backends.sh for why this is
# asked of the seat rather than worked out from session states.
if [ -z "${XDG_VTNR:-}" ] || [ -z "${XDG_SESSION_ID:-}" ]; then
    session=$(loginctl show-seat seat0 -p ActiveSession --value 2>/dev/null || true)
    if [ -z "$session" ]; then
        echo "no active session on seat0; switch to a TTY and log in" >&2
        exit 1
    fi
    vt=$(loginctl show-session "$session" -p VTNr --value 2>/dev/null || true)
    if [ -z "$vt" ]; then
        echo "could not read VTNr for session $session; switch to a TTY and log in" >&2
        exit 1
    fi
    export XDG_SESSION_ID=$session XDG_VTNR=$vt
    echo "using session $session on tty$vt" >&2
fi

# The windows the shell lays out. Not a dependency of the compositor, so it is
# found on PATH or fetched — the same rule bench-vkcube.sh uses for vkcube.
client_bin=$(command -v foot || true)
if [ -z "$client_bin" ]; then
    echo "fetching a terminal for the windows..." >&2
    client_bin=$(nix build --no-link --print-out-paths nixpkgs#foot)/bin/foot
fi

declare -A binary
for backend in "${backends[@]}"; do
    echo "building .#$backend (nothing is on screen until every build is done)..." >&2
    binary[$backend]=$(nix build "$here#$backend" --no-link --print-out-paths)/bin/viewport
    [ -x "${binary[$backend]}" ] || {
        echo "no viewport binary in ${binary[$backend]%"/bin/viewport"}" >&2
        exit 1
    }
done

mkdir -p "$outroot"
for backend in "${backends[@]}"; do
    echo >&2
    echo "=== $backend ===" >&2
    # Repeated, because the vkcube runs taught this the hard way: session CPU
    # varied more between runs of one backend than between backends, and a
    # single run of anything here would have been noise reported as a finding.
    : >"$outroot/$backend.jsonl"
    for run in $(seq 1 "$runs"); do
        echo "  run $run/$runs" >&2
        python3 "$here/scripts/bench-shell.py" \
            --viewport "${binary[$backend]}" \
            --out "$outroot/$backend/run$run" \
            --seconds "$seconds" \
            --clients "$clients" \
            --client-bin "$client_bin" >>"$outroot/$backend.jsonl"
    done
    cat "$outroot/$backend.jsonl" >&2
done

echo >&2
echo "results under $outroot" >&2
python3 - "$outroot" "${backends[@]}" <<'PY' | tee "$outroot/summary.md"
import json, pathlib, statistics, sys

root, backends = pathlib.Path(sys.argv[1]), sys.argv[2:]
print("# The shell under load, whole desktop counted\n")
print("| backend | idle cpu % | load cpu % | of which compositor % | shell fps "
      "| animating fps | steadiness | gap p50 ms | gap p95 ms | gap max ms "
      "| hitches/s | stalls/s | idle pss MB | load pss MB | peak pss MB "
      "| processes |")
print("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- "
      "| --- | --- | --- | --- |")
nested = False
for backend in backends:
    path = root / f"{backend}.jsonl"
    if not path.exists():
        continue
    runs = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    if not runs:
        continue
    # The median of each column independently. Not one representative run: the
    # columns are measuring different things and the middle run of one is not
    # the middle run of another.
    r = {key: statistics.median(run[key] for run in runs) for key in runs[0]}
    nested = nested or any(run.get("nested") for run in runs)

    # A run whose log carried no pacing line has no gap columns at all, and a
    # zero would read as a desktop that paced perfectly rather than one that was
    # never measured. See `shell_pacing_windows`.
    paced = r.get("shell_pacing_windows", 0)

    def column(key, spec, r=r, paced=paced):
        return format(r.get(key, 0.0), spec) if paced else "—"

    print(
        f"| {backend} | {r['idle_cpu_pct']:.1f} | {r['load_cpu_pct']:.1f} "
        f"| {r['compositor_cpu_pct']:.1f} | {r.get('shell_fps', 0):.1f} "
        f"| {r.get('shell_fps_animating', 0):.0f} "
        f"| {r.get('shell_fps_cov', 0):.2f} "
        f"| {column('shell_gap_p50', '.2f')} "
        f"| {column('shell_gap_p95', '.2f')} "
        f"| {column('shell_gap_max', '.1f')} "
        f"| {column('shell_hitches_per_s', '.2f')} "
        f"| {column('shell_stalls_per_s', '.2f')} "
        f"| {r['idle_pss_mb']:.0f} | {r['load_pss_mb']:.0f} "
        f"| {r['peak_pss_mb']:.0f} | {r['processes']} |"
    )
print("\nMedian of every run. CPU is the compositor and every process it started,")
print("over the run. Memory is PSS across the same tree: RSS would count a shared")
print("engine once per process that maps it, which for CEF and Chromium is four or")
print("five times.\n")
print("`shell fps` is the median second of the whole load, which alternates between")
print("an overview that repaints hard and a desktop that repaints twice a second, so")
print("it measures the mixture. `animating fps` is the mean of the seconds the shell")
print("was actually painting, and `steadiness` is that column's coefficient of")
print("variation — spread over mean, so lower is steadier. Read it: a backend that")
print("swings between 10 and 89 frames a second looks like stutter to a person even")
print("though it painted more frames than one holding a flat 26.\n")
print("`gap` is the interval between two consecutive shell frames: the median and")
print("95th percentile of the loaded seconds, the worst one in the run, and per")
print("second how many gaps were over max(2 x the panel's period, 50 ms) — a")
print("hitch — and over 250 ms — a stall, which is the desktop visibly freezing.")
print("These are the columns `steadiness` cannot produce: one backend can hold a")
print("flatter rate and stutter more, and this is where that shows. Compare them")
print("against `steadiness` and `shell fps`, never on their own: a desktop idling")
print("at four frames a second has four gaps of 250 ms every second and nothing")
print("wrong with it.\n")
if nested:
    print("**These runs were nested.** The numbers are indicative only, and are")
    print("never a benchmark: a nested compositor's frames are paced by the")
    print("compositor it is inside, not by a panel, so its gaps describe that")
    print("presentation path as much as this one. Re-run from a TTY before")
    print("quoting anything here.\n")
print("## Every run\n")
print("| backend | load cpu % | load pss MB | shell fps | animating fps | steadiness "
      "| gap p50 ms | gap p95 ms | gap max ms | hitches/s | stalls/s |")
print("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |")
for backend in backends:
    path = root / f"{backend}.jsonl"
    if not path.exists():
        continue
    runs = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    cpu = ", ".join(f"{run['load_cpu_pct']:.1f}" for run in runs)
    pss = ", ".join(f"{run['load_pss_mb']:.0f}" for run in runs)
    fps = ", ".join(f"{run.get('shell_fps', 0):.0f}" for run in runs)
    anim = ", ".join(f"{run.get('shell_fps_animating', 0):.0f}" for run in runs)
    cov = ", ".join(f"{run.get('shell_fps_cov', 0):.2f}" for run in runs)

    def each(key, spec, runs=runs):
        return ", ".join(
            format(run[key], spec) if run.get("shell_pacing_windows") else "—"
            for run in runs
            if key in run
        ) or "—"

    print(
        f"| {backend} | {cpu} | {pss} | {fps} | {anim} | {cov} "
        f"| {each('shell_gap_p50', '.2f')} | {each('shell_gap_p95', '.2f')} "
        f"| {each('shell_gap_max', '.1f')} | {each('shell_hitches_per_s', '.2f')} "
        f"| {each('shell_stalls_per_s', '.2f')} |"
    )
PY
