#!/usr/bin/env bash
# The lock delay: a lock asked for stands the outputs black for the delay,
# and only then actually locks. `idle.lock_delay` is the knob; no knob, no
# delay, and the lock is immediate as it has always been.
#
# Two things are asserted here that the unit tests cannot see from the
# outside: the outputs really do go black while the session is still
# unlocked (the desktop visible in the capture before the delay, gone during
# it, and the lock window never painted), and the countdown does not run
# through activity — a deliberate act during the black phase cancels the
# lock rather than letting it fire at second two regardless.
#
# Modeled on lock-builtin.test.sh: same harness, same capture client
# discipline, same PID-only cleanup. The deliberate act is a real key
# through a virtual keyboard (`tests/virtual-keyboard-client.c`), because
# the control socket's synthetic input carries no idle-activity half and
# cannot cancel anything — `input.key` would prove the opposite of what
# this file claims.
set -uo pipefail

VIEWPORT=${1:?usage: lock-delay.test.sh VIEWPORT CAPTURE_CLIENT PAINT_CLIENT VIRTUAL_KEYBOARD_CLIENT}
CAPTURE_CLIENT=${2:?}
PAINT_CLIENT=${3:?}
VIRTUAL_KEYBOARD_CLIENT=${4:?}

WORK=$(mktemp -d)
LOG="$WORK/viewport.log"
COMPOSITOR_PID=
PAINT_PID=

cleanup() {
	[ -n "$PAINT_PID" ] && kill "$PAINT_PID" 2>/dev/null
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

unset WAYLAND_DISPLAY
mkdir -p "$WORK/runtime"
chmod 700 "$WORK/runtime"
export XDG_RUNTIME_DIR="$WORK/runtime"
export VIEWPORT_LOG="${VIEWPORT_LOG:-viewport=debug}"

# Five seconds of black phase: long enough that a capture and a keypress
# both land inside the window on a slow runner, short enough that waiting
# out a cancelled countdown costs seconds rather than patience. Every
# wait below that has to outlast the delay is derived from this, so the
# two cannot drift apart.
DELAY=5
printf '{ "idle": {"lock_delay": %s} }\n' "$DELAY" >"$WORK/delay.json"

SOCKET=
start_compositor() {
	local config=$1
	"$VIEWPORT" --headless --config "$config" >"$LOG" 2>&1 &
	COMPOSITOR_PID=$!
	WAYLAND_DISPLAY=
	SOCKET=
	for _ in $(seq 100); do
		WAYLAND_DISPLAY=$(grep -o 'WAYLAND_DISPLAY=[A-Za-z0-9_-]*' "$LOG" \
			| head -1 | cut -d= -f2)
		SOCKET=$(sed -n 's/.*control socket at \(.*\)$/\1/p' "$LOG" | head -1)
		[ -n "$WAYLAND_DISPLAY" ] && [ -n "$SOCKET" ] && break
		kill -0 "$COMPOSITOR_PID" 2>/dev/null || break
		sleep 0.1
	done
	[ -n "$WAYLAND_DISPLAY" ] && [ -n "$SOCKET" ] || return 1
	export WAYLAND_DISPLAY
	return 0
}

msg() {
	"$VIEWPORT" msg --socket "$SOCKET" "$@"
}

status=0
fail() {
	echo "FAIL $1"
	status=1
}

# How many times a log line has been said. The phases below count rather
# than grep once, so the second lock's lines cannot be satisfied by the
# first lock's.
count_log() {
	grep -c "$1" "$LOG" 2>/dev/null || true
}

# Wait (in tenths of a second) for a log line to have been said $3 times.
wait_for_count() {
	local pattern=$1 want=$2 tenths=$3 _
	for _ in $(seq "$tenths"); do
		[ "$(count_log "$pattern")" -ge "$want" ] && return 0
		sleep 0.1
	done
	[ "$(count_log "$pattern")" -ge "$want" ]
}

# Ask for a lock, the way the `lock` binding and the power menu's row do.
ask_lock() {
	if ! msg -t session.lock >"$WORK/msg.log" 2>&1; then
		echo "FAIL the compositor would not take a lock"
		cat "$WORK/msg.log"
		sed -n '1,60p' "$LOG"
		exit 2
	fi
}

# Every pixel black, as the capture client decides it. Redirected so a
# failure can show what the capture actually saw.
capture_black() {
	"$CAPTURE_CLIENT" --output 000000 >"$WORK/capture.log" 2>&1
}

if ! start_compositor "$WORK/delay.json"; then
	echo "FAIL the compositor never published a wayland socket"
	tail -20 "$LOG"
	exit 2
fi
echo "ok   the compositor is up on $WAYLAND_DISPLAY"

"$PAINT_CLIENT" lock-delay 1920 1080 0 ffff0000 ffff0000 \
	>"$WORK/paint.log" 2>&1 &
PAINT_PID=$!

placed=
for _ in $(seq 100); do
	if grep -qE 'view .* (boxed|placed at)' "$LOG"; then
		placed=yes
		break
	fi
	kill -0 "$PAINT_PID" 2>/dev/null || break
	sleep 0.1
done
if [ -z "$placed" ]; then
	echo "FAIL the red window was never placed, so there is nothing on"
	echo "     screen for the lock to hide and the test would pass anyway"
	tail -20 "$WORK/paint.log"
	sed -n '1,60p' "$LOG"
	exit 2
fi
echo "ok   the red window is on screen"

# The desktop the black phase has to hide, proven present by capture
# rather than by the placement line above: a headless desk with nothing
# visible is already black, and "black during the delay" would then pass
# against a compositor that never stood anything down at all.
if capture_black; then
	echo "FAIL nothing visible on screen before the lock, so the test would"
	echo "     pass no matter what the delay did"
	tail -20 "$WORK/capture.log"
	tail -20 "$LOG"
	exit 2
fi
echo "ok   the desktop is visible in the capture before the delay"

# ── First lock: a deliberate act during the black phase cancels it ─────────

ask_lock
if ! wait_for_count "lock: standing black for" 1 50; then
	echo "FAIL no black phase before the lock"
	grep -i "lock" "$LOG" | tail -10
	exit 2
fi

# Still inside the window: the capture is black and the session has not
# locked. The black is a blanked output, not a lock screen — there is no
# lock yet for a screen to be drawn over, and the log must not claim one.
if capture_black; then
	echo "ok   the capture is black during the delay, before any lock"
else
	fail "the desktop is still visible during the black phase"
	tail -5 "$WORK/capture.log"
fi
if [ "$(count_log 'lock: delay over; locking')" -eq 0 ] \
	&& ! grep -q "session locked" "$LOG"; then
	echo "ok   and the session is not locked during the black phase"
else
	fail "the lock fired inside its own delay window"
fi

# The deliberate act: one key press and release through a virtual
# keyboard, which reaches the same idle-activity path a physical
# keyboard's does. Sent well inside the window — the capture above is
# the only thing between the arm and here, and it takes a fraction of
# the delay on anything this suite runs on.
if ! "$VIRTUAL_KEYBOARD_CLIENT" >"$WORK/vkb.log" 2>&1; then
	fail "could not send a deliberate key during the black phase"
	cat "$WORK/vkb.log"
fi

# Past where the delay would have run out. A countdown that activity
# merely fails to reset — or a key that never became activity — fires
# here, at its original second, and says so.
sleep $((DELAY + 2))
if [ "$(count_log 'lock: delay over; locking')" -eq 0 ]; then
	echo "ok   the cancelled lock did not fire when the delay ran out"
else
	fail "the lock fired at expiry despite the keypress during the black phase"
	grep -E "lock:|session locked" "$LOG" | tail -5
fi
if ! grep -q "session locked" "$LOG"; then
	echo "ok   and the session never locked"
else
	fail "a cancelled lock delay locked the session anyway"
fi

# The cancel woke the outputs: the desktop the delay hid is back in the
# capture. (The wake is also what makes the second lock below a fresh
# arm rather than a re-ask over a scaled-down, still-pending one.)
if capture_black; then
	fail "the outputs stayed black after the cancel woke them"
	tail -5 "$WORK/capture.log"
else
	echo "ok   and the desktop is visible again after the cancel"
fi

# ── Second lock: left alone, the delay runs out and the lock lands ─────────

ask_lock
if ! wait_for_count "lock: standing black for" 2 50; then
	echo "FAIL the second lock never stood the outputs black"
	grep -i "lock" "$LOG" | tail -10
	exit 2
fi

if capture_black; then
	echo "ok   the second delay is black in the capture too"
else
	fail "the desktop is visible during the second black phase"
	tail -5 "$WORK/capture.log"
fi
if [ "$(count_log 'lock: delay over; locking')" -eq 0 ]; then
	echo "ok   and still unlocked while the second delay runs"
else
	fail "the second lock fired inside its own delay window"
fi

if wait_for_count "lock: delay over; locking" 1 100; then
	echo "ok   the lock fired when the delay ran out"
else
	fail "the delayed lock never fired"
	grep -i "lock" "$LOG" | tail -10
fi

if grep -q "session locked" "$LOG"; then
	echo "ok   and the session locked"
else
	fail "the delayed lock fired without locking the session"
fi

if capture_black; then
	echo "ok   and the lock screen is black"
else
	fail "the desktop is still on screen behind a locked session"
	tail -5 "$WORK/capture.log"
fi

exit "$status"
