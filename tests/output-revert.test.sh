#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# The display-change countdown, end to end over the control socket.
#
# A risky `output.configure` (here a rotation) is provisional: the
# compositor snapshots the desk, arms `OUTPUT_REVERT_AFTER`, and puts the
# monitors back unless somebody says they can see it. `output.confirm`
# (Keep) cancels that; doing nothing is the same as `output.revert`.
#
#   1. configure -> rotation lands in `output.layout` (the shell sees it);
#   2. let the timer expire -> the previous mode returns on its own;
#   3. configure again -> send `output.confirm` -> wait past the deadline
#      -> the change stands (no silent revert after Keep).
#
# The deadline is shortened with VIEWPORT_OUTPUT_REVERT_SECS so this does
# not take twelve wall-clock seconds; the 12 s production value is pinned
# by a unit test in state.rs. Run via scripts/integration.sh, or directly:
#
#   tests/output-revert.test.sh target/debug/viewport
set -uo pipefail

VIEWPORT=${1:?usage: output-revert.test.sh VIEWPORT}
if [ ! -x "$VIEWPORT" ]; then
	echo "missing $VIEWPORT — build first" >&2
	exit 2
fi
VIEWPORT=$(realpath "$VIEWPORT")

# The shared check for whether this compositor honoured the debug-only trust
# variable this suite sets below.
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/tests/support/ipc-trust.sh"

WORK=$(mktemp -d /tmp/vp-XXXXXX)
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

failures=0
check() {
	local what=$1 expected=$2 got=$3
	if [ "$expected" = "$got" ]; then
		echo "ok: $what"
	else
		echo "FAIL: $what — wanted $expected, got $got" >&2
		failures=$((failures + 1))
	fi
}

unset WAYLAND_DISPLAY
unset DISPLAY
export XDG_RUNTIME_DIR="$WORK"
# Shorten the 12 s confirmation window so expiry is observable in a suite
# run. The shell's own 13 s UI mirror only retires the Keep bar; the
# compositor's timer is authoritative, and it is the one under test here.
export VIEWPORT_OUTPUT_REVERT_SECS=2.5
# The control socket treats a same-UID process as untrusted unless it is
# the shell the compositor started or the binary itself. This test drives
# the socket from python3, so name that executable as trusted, exactly as
# output-order.test.sh does. Debug builds honour the variable; a release
# build refuses it, and require_ipc_trust_exe below skips (77) with the
# reason named.
export VIEWPORT_IPC_TRUST_EXE="$(command -v python3)"

printf '{ "layout": "tiling" }\n' >"$WORK/config.json"

"$VIEWPORT" --headless -c "$WORK/config.json" >"$LOG" 2>&1 &
COMPOSITOR_PID=$!

SOCKET=
for _ in $(seq 300); do
	SOCKET=$(sed -n 's/.*control socket at \(.*\)$/\1/p' "$LOG" | head -1)
	[ -n "$SOCKET" ] && break
	kill -0 "$COMPOSITOR_PID" 2>/dev/null || break
	sleep 0.1
done
if [ -z "$SOCKET" ]; then
	echo "FAIL the compositor never published its socket" >&2
	tail -20 "$LOG" >&2
	exit 2
fi
echo "ok   the compositor is up, socket at $SOCKET"

# A release build refuses VIEWPORT_IPC_TRUST_EXE, and the messages this suite
# sends are privileged. Skip with the debug build named rather than report
# the refusal as a compositor bug.
require_ipc_trust_exe "$LOG"

# One python process holds the socket across both cases (the compositor
# closes a client on hangup before reading, so send-then-close drops the
# command). It prints one KEY=VALUE line per check; the bash checks below
# turn each into a pass/fail so a failure reads in shell terms.
RESULTS=$(timeout 90 python3 - "$SOCKET" <<'PY'
import json, socket, sys, time

sock_path = sys.argv[1]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.settimeout(0.25)
buf = b""
layout = None  # last output.layout seen on this connection


def drain(secs):
    """Collect layouts for `secs`; return the last one seen (or None)."""
    global buf, layout
    end = time.monotonic() + secs
    seen = None
    while time.monotonic() < end:
        try:
            chunk = s.recv(65536)
        except Exception:
            continue
        if not chunk:
            break
        buf += chunk
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            try:
                msg = json.loads(line.decode(errors="replace"))
            except Exception:
                continue
            if msg.get("type") == "output.layout":
                layout = msg
                seen = msg
    return seen


def send(msg):
    s.sendall((json.dumps(msg) + "\n").encode())


def transform_of(msg):
    if not msg:
        return "none"
    for out in msg.get("outputs", []):
        if out.get("name") == "HEADLESS-1":
            return out.get("transform", "?")
    return "missing"


def query_transform():
    before = layout
    send({"type": "output.query"})
    got = drain(2.0)
    return transform_of(got or layout or before)


def wait_for_transform(want, secs):
    """Drain until `layout` shows `want` for HEADLESS-1, or `secs` pass."""
    end = time.monotonic() + secs
    while time.monotonic() < end:
        drain(0.25)
        if transform_of(layout) == want:
            return True
    return transform_of(layout) == want


# Baseline: the headless output starts unrotated.
send({"type": "output.query"})
drain(1.0)
print(f"baseline={transform_of(layout)}")

# --- Case 1: expiry reverts -------------------------------------------
# A rotation is risky, so it arms the countdown. The new layout reaches
# the shell (this socket), then the deadline puts the old one back with
# no further message — that silence is the property under test. The
# shortened window (2.5 s) leaves room to observe the applied layout
# before it lapses; both halves are waited for, never raced.
send({"type": "output.configure", "name": "HEADLESS-1", "transform": "90"})
applied = wait_for_transform("90", 2.0)
print(f"after_configure={transform_of(layout) if applied else 'missed:' + transform_of(layout)}")

# Poll past the shortened deadline (2.5 s) plus slack for the loop.
deadline = time.monotonic() + 8.0
reverted = "timeout"
while time.monotonic() < deadline:
    drain(0.4)
    if transform_of(layout) == "normal":
        reverted = "normal"
        break
print(f"after_expiry={reverted}")
print(f"after_expiry_query={query_transform()}")

# --- Case 2: Keep cancels the revert -----------------------------------
before = transform_of(layout)
send({"type": "output.configure", "name": "HEADLESS-1", "transform": "180"})
applied2 = wait_for_transform("180", 2.0)
print(f"case2_before={before}")
print(f"case2_after_configure={transform_of(layout) if applied2 else 'missed:' + transform_of(layout)}")
send({"type": "output.confirm"})
# Wait well past the deadline; a state poll afterwards must still say 180.
drain(4.0)
print(f"case2_after_deadline={transform_of(layout)}")
print(f"case2_query={query_transform()}")

# Still answering at the end is part of the contract.
send({"type": "output.query"})
drain(1.0)
print(f"alive={'yes' if layout is not None else 'no'}")
PY
)
status=$?
if [ "$status" -ne 0 ]; then
	echo "FAIL: the socket driver exited $status" >&2
fi

get() { printf '%s\n' "$RESULTS" | sed -n "s/^$1=//p" | tail -1; }
printf '%s\n' "$RESULTS"

check "the headless output starts unrotated" "normal" "$(get baseline)"
check "a risky configure lands in output.layout (the shell observes it)" "90" "$(get after_configure)"
check "letting the timer expire puts the previous mode back" "normal" "$(get after_expiry)"
check "and a fresh query agrees the rotation is gone" "normal" "$(get after_expiry_query)"
check "a second risky configure applies" "180" "$(get case2_after_configure)"
check "Keep (output.confirm) holds past the deadline" "180" "$(get case2_after_deadline)"
check "and a fresh query still shows the kept rotation" "180" "$(get case2_query)"
check "and the compositor is still answering at the end" "yes" "$(get alive)"

if [ "$status" -ne 0 ] || [ "$failures" -ne 0 ]; then
	echo "FAIL: output revert checks ($failures failed)" >&2
	tail -30 "$LOG" >&2
	exit 1
fi
echo "all output-revert checks passed"
