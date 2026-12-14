#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Run the compositor on real hardware, from a TTY.
#
# The binary dlopens libvulkan, libgbm, libEGL and libwayland rather than
# linking them, so it needs the dev shell's library path at *run* time and not
# only at build time. Getting that wrong produces "Failed to load the Vulkan
# library", which says nothing about the cause — so this script re-enters the
# dev shell itself rather than relying on anyone remembering.
#
#   ./scripts/run-drm.sh                    # release build if present, else debug
#   ./scripts/run-drm.sh --exit-after 120   # stop by itself after two minutes
#   ./scripts/run-drm.sh --layout canvas    # or tiling, scrolling, solar, matrix
#   ./scripts/run-drm.sh --headless         # any argument is passed through
set -euo pipefail

# Which layout model to start in, overriding the config file's "layout".
#
# Passed straight through — the compositor has taken --layout since the solar
# layout landed — so the only thing done here is checking the name. That is
# worth doing at this end: the compositor warns and carries on with whatever it
# had, and a warning scrolling past on a TTY at the moment a session starts is
# not something anybody reads. What you see instead is the layout you did not
# ask for, and no reason given.
for arg in "$@"; do
    case $arg in
        --layout=*) layout=${arg#--layout=} ;;
        --layout) want_layout=1; continue ;;
        *) [ "${want_layout:-}" = 1 ] && layout=$arg; want_layout= ;;
    esac
done
case "${layout:-tiling}" in
    tiling | scrolling | solar | matrix | canvas) ;;
    *)
        echo "unknown layout '${layout}': expected tiling, scrolling, solar, matrix or canvas." >&2
        exit 1
        ;;
esac

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

# Which binary, decided before any dev shell is entered: the shell to
# enter depends on it. A build with the in-process WPE shell linked in
# needs .#wpe's library path; anything else — a plain cargo build, or a
# packaged (non-WPE/in-process-less) build whose shell runs out of
# process — needs only .#rust's, and entering .#wpe for it means
# building four hours of WebKit no cache has, to run a binary that
# never loads it. VIEWPORT_NIX_SHELL overrides the choice entirely
# (a shell attribute name, e.g. wpe, rust or default).
#
# --features wpe is not the default: the shell needs WebKit, and everything
# else builds and tests without it.
binary="$here/target/release/viewport"
[ -x "$binary" ] || binary="$here/target/debug/viewport"
if [ ! -x "$binary" ]; then
    echo "no binary; build one first:" >&2
    echo "  nix develop .#rust --command cargo build -p viewport" >&2
    echo "  nix develop .#wpe --command cargo build -p viewport --features wpe" >&2
    exit 1
fi

# Re-enter the dev shell once, then come back here with the flag set.
if [ -z "${VIEWPORT_DEV_SHELL:-}" ]; then
    dev_shell=${VIEWPORT_NIX_SHELL:-rust}
    if grep -qa "starting the shell at" "$binary"; then
        dev_shell=${VIEWPORT_NIX_SHELL:-wpe}
    fi
    echo "entering the dev shell ($dev_shell) for the library path..." >&2
    exec nix develop "$here#$dev_shell" --command \
        env VIEWPORT_DEV_SHELL=1 "${BASH_SOURCE[0]}" "$@"
fi

# sudo drops LD_LIBRARY_PATH, which is the other way to arrive here without a
# working environment. libseat means root is not needed anyway.
if [ "$(id -u)" = 0 ]; then
    echo "run this as your own user: libseat and logind handle the permissions," >&2
    echo "and sudo strips the library path this needs." >&2
    exit 1
fi

# The in-process shell is behind a feature flag, and `cargo test` builds
# this same path without it — so a test run silently replaces a working
# binary with one that has no in-process web engine in it. What that looks
# like is a session that comes up grey where the wallpaper and the bar
# should be, with nothing on screen to say why.
#
# Warned about rather than refused: this string exists only in a build
# with the in-process WPE shell (`#[cfg(feature = "wpe")] start_shell`).
# A build without it is legitimate — it runs the shell out of process
# when a sibling shell binary is present, and it is also how you run
# the compositor with no shell at all, which is a perfectly good thing
# to be able to do on a TTY. Refusing those outright was wrong; the
# grey-session trap is still named, loudly, so it is not mistaken for
# a compositor bug when it does happen by accident.
#
# This string exists only in a build that has the in-process shell.
if ! grep -qa "starting the shell at" "$binary"; then
    echo "warning: $binary has no in-process WPE shell in it: built without" >&2
    echo "--features wpe, or overwritten by a cargo test run. It will run" >&2
    echo "with an out-of-process shell if one is beside it, and with no" >&2
    echo "shell at all otherwise — a grey session with no wallpaper/bar" >&2
    echo "is that, not a compositor failure. A WPE build is:" >&2
    echo "  nix develop .#wpe --command cargo build --release -p viewport --features wpe" >&2
fi

# A seat with a VT. Without one libseat has nothing to take devices from, and
# the failure is a permission error that looks like a device problem.
if [ -z "${XDG_VTNR:-}" ]; then
    echo "warning: no XDG_VTNR, so this is probably not a TTY login." >&2
    echo "         DRM needs a seat; expect 'Operation not permitted'." >&2
fi

# Default to arguments that make the first run diagnosable rather than silent.
# Debug by default. Every bring-up question so far has been "what did the shell
# and the compositor actually say to each other", and an info-level log cannot
# answer it — three runs were spent re-running to get one. Override with
# VIEWPORT_LOG=info for a quiet run.
: "${VIEWPORT_LOG:=debug}"
export VIEWPORT_LOG

log="${VIEWPORT_LOG_FILE:-/tmp/viewport-drm.log}"
echo "logging to $log" >&2
echo "Ctrl+Alt+F1..F12 switches VT, Ctrl+Alt+Backspace quits." >&2
echo "If neither works, --exit-after 120 makes it stop on its own," >&2
echo "or run ./scripts/quit.sh from another TTY." >&2

# Passed through unchanged if the caller supplied their own backend flag.
case " $* " in
    *" --drm "* | *" --headless "*) set -- "$@" ;;
    *) set -- --drm "$@" ;;
esac

# Not exec: exit with the compositor's status (PIPESTATUS[0]) even if tee
# fails, rather than pipefail surfacing tee's failure as the run's result.
if "$binary" "$@" 2>&1 | tee "$log"; then
    exit 0
else
    status=${PIPESTATUS[0]}
    exit "$status"
fi
