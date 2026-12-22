#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# Hostile virtual-keyboard keymaps must be refused without faulting the
# compositor or dropping the keymap a device already had.
#
# FIXES #96 fixed a SIGBUS in the Smithay fork where a client-supplied keymap
# fd was mapped for the client's unsigned `size` and parsed: a length past EOF
# faults on access, a truncated file faults after the length check, and a
# zero or over-1-MiB size had no bound at all. Eight Smithay unit tests pin
# the parser; this runs the same shapes through Viewport's own Wayland client
# harness so a return to the mapping path is caught at the compositor's edge,
# not only in the fork's unit tests.
#
#   tests/virtual-keyboard-keymap.test.sh VIEWPORT VIRTUAL_KEYBOARD_CLIENT
set -uo pipefail

VIEWPORT=${1:?usage: virtual-keyboard-keymap.test.sh VIEWPORT VIRTUAL_KEYBOARD_CLIENT}
VIRTUAL_KEYBOARD_CLIENT=${2:?}

for binary in "$VIEWPORT" "$VIRTUAL_KEYBOARD_CLIENT"; do
	if [ ! -x "$binary" ]; then
		echo "missing $binary — build first (scripts/integration.sh builds the clients)" >&2
		exit 2
	fi
done

WORK=$(mktemp -d)
LOG="$WORK/viewport.log"
COMPOSITOR_PID=

cleanup() {
	if [ -n "$COMPOSITOR_PID" ] && kill -0 "$COMPOSITOR_PID" 2>/dev/null; then
		kill -TERM "$COMPOSITOR_PID" 2>/dev/null
		for _ in $(seq 20); do
			kill -0 "$COMPOSITOR_PID" 2>/dev/null || break
			sleep 0.1
		done
		kill -KILL "$COMPOSITOR_PID" 2>/dev/null
	fi
	rm -rf "$WORK"
}
trap cleanup EXIT

# Off whatever session is already running: this starts its own compositor and
# must not join, or be joined to, the developer's own session or config.
unset WAYLAND_DISPLAY
export XDG_RUNTIME_DIR="$WORK/runtime"
export XDG_STATE_HOME="$WORK/state"
export XDG_CONFIG_HOME="$WORK/config"
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME"
chmod 700 "$XDG_RUNTIME_DIR"

# Keep the smithay warning that records each refusal in the log alongside the
# compositor's own lines, and keep default info-level warnings visible when a
# caller does not override VIEWPORT_LOG.
export VIEWPORT_LOG="${VIEWPORT_LOG:-viewport=debug,smithay=warn}"

printf '{ "layout": "tiling", "tray": false, "idle": {} }\n' >"$WORK/config.json"

"$VIEWPORT" --headless --config "$WORK/config.json" >"$LOG" 2>&1 &
COMPOSITOR_PID=$!

WAYLAND_DISPLAY=
for _ in $(seq 100); do
	WAYLAND_DISPLAY=$(grep -o 'WAYLAND_DISPLAY=[A-Za-z0-9_-]*' "$LOG" \
		| head -1 | cut -d= -f2)
	[ -n "$WAYLAND_DISPLAY" ] && break
	kill -0 "$COMPOSITOR_PID" 2>/dev/null || break
	sleep 0.1
done
if [ -z "$WAYLAND_DISPLAY" ]; then
	echo "FAIL the compositor never published a wayland socket"
	tail -20 "$LOG"
	exit 2
fi
export WAYLAND_DISPLAY
echo "ok   the compositor is up on $WAYLAND_DISPLAY"

status=0
fail() {
	echo "FAIL $1"
	status=1
}

if "$VIRTUAL_KEYBOARD_CLIENT" --hostile-keymaps >"$WORK/hostile.log" 2>&1; then
	echo "ok   the hostile-keymap client completed"
	sed 's/^/     /' "$WORK/hostile.log"
else
	fail "the hostile-keymap client returned non-zero"
	cat "$WORK/hostile.log"
	sed -n '1,80p' "$LOG"
fi

if kill -0 "$COMPOSITOR_PID" 2>/dev/null; then
	echo "ok   the compositor is still alive"
else
	fail "the compositor died on a hostile keymap"
fi

# The normal path still works on the same compositor after the refusals.
if "$VIRTUAL_KEYBOARD_CLIENT" >"$WORK/normal.log" 2>&1; then
	echo "ok   a normal virtual key still arrives"
	sed 's/^/     /' "$WORK/normal.log"
else
	fail "the normal virtual keyboard path broke after hostile keymaps"
	cat "$WORK/normal.log"
fi

if kill -0 "$COMPOSITOR_PID" 2>/dev/null; then
	echo "ok   and the compositor is still alive at the end"
else
	fail "the compositor died after the normal virtual key"
fi

# Three shapes, sent twice (after an accepted keymap, and before any keymap):
# the server-side warning is the evidence that all six requests reached it and
# were refused rather than the client failing to send them.
refusals=$(grep -c 'Invalid virtual keyboard keymap' "$LOG" 2>/dev/null || true)
refusals=${refusals:-0}
if [ "$refusals" -ge 6 ]; then
	echo "ok   the compositor refused all six hostile keymap requests"
else
	fail "the compositor logged $refusals hostile-keymap refusals, expected at least 6"
	grep -i 'virtual keyboard\|keymap' "$LOG" | tail -20
fi

exit "$status"
