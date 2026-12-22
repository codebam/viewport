#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# A fullscreen request that is a property write is answered. Wine — and
# FINAL FANTASY XVI under it — sets `_NET_WM_STATE_FULLSCREEN` by writing the
# property after the map, not by sending the EWMH `ClientMessage`; the
# property is the WM's, so nothing read it back and the window stayed in its
# tile. The compositor has to hear the write and publish the window as
# fullscreen the same way it does for the `ClientMessage` shape, which is what
# this watches for: a `wlr-foreign-toplevel-management` client, started before
# anything maps, prints the toplevel's state once per change — see its `watch`
# mode — and `fullscreen=1` after the write is the answer.
#
# The `post` phase is the control: that shape worked before the property was
# ever read back, so a compositor that answers neither fails there. The `prop`
# phase additionally requires the state to have been published as `fullscreen=0`
# first, so a window that simply mapped fullscreen cannot pass it.
#
# The `maximize-prop` and `maximize-client` phases do the same for
# `_NET_WM_STATE_MAXIMIZED_VERT`/`_HORZ`, both halves of the state the WM
# reads: the property write and the EWMH `ClientMessage` ADD, then a clear
# (property rewrite without the atoms) or TOGGLE back off, requiring
# `maximized=1` to be published before `maximized=0` returns.
#
# The `minimize-client` and `minimize-prop` phases drive the other half of the
# window-state contract: a client deiconifying itself (WM_CHANGE_STATE
# NormalState or clearing `_NET_WM_STATE_HIDDEN`) restores the window and the
# keyboard with it, which the watcher's minimized=1 -> minimized=0/activated=1
# transition and the client's `refocused` line both have to show.
#
#   tests/xwayland-fullscreen.test.sh build/viewport [path/to/foreign-toplevel-client]
#
# With no second argument the foreign-toplevel client is generated and
# compiled here, so the suite runs against a plain compositor build too.
set -uo pipefail

viewport=${1:?usage: xwayland-fullscreen.test.sh VIEWPORT [FT_CLIENT]}
ft_client=${2:-}

if [ ! -x "$viewport" ]; then
	echo "missing $viewport — build first" >&2
	exit 2
fi


strict_tests() {
	case "${VIEWPORT_STRICT_TESTS:-}" in
	"") ;;
	0|false) return 1 ;;
	*) return 0 ;;
	esac
	case "${CI:-}" in
	""|0|false) return 1 ;;
	*) return 0 ;;
	esac
}

# A dependency this suite cannot run without. Outside strict mode that is
# the automake skip (77) a machine without the package has always had;
# under VIEWPORT_STRICT_TESTS or CI it is a failure, because a green run
# over a suite that never ran is exactly what strict mode exists to
# prevent. Mirrors tests/view-ipc.test.sh, the one suite that already
# enforced this. VIEWPORT_STRICT_TESTS=0 forces the old skip under CI.
# Capability probes further down (an X server without an extension, a bus
# with no portal frontend) stay plain 77s: they describe the machine, not
# a package this shell is missing.
skip_or_fail() {
	if strict_tests; then
		echo "FAIL: $1" >&2
		exit 1
	fi
	echo "SKIP: $1"
	exit 77
}

if ! pkg-config --exists x11; then
	skip_or_fail "no libX11 to build the X client against"
fi

if ! command -v Xwayland >/dev/null 2>&1; then
	skip_or_fail "no Xwayland for the compositor to spawn"
fi

root=$(cd "$(dirname "$0")/.." && pwd)
workdir=$(mktemp -d)
viewport_pid=
watcher_pid=
client_pid=

cleanup() {
	for pid in "$client_pid" "$watcher_pid" "$viewport_pid"; do
		[ -n "$pid" ] && kill "$pid" 2>/dev/null
	done
	wait 2>/dev/null
	rm -rf "$workdir"
}
trap cleanup EXIT

if [ -z "$ft_client" ]; then
	if ! command -v wayland-scanner >/dev/null 2>&1; then
		skip_or_fail "no wayland-scanner to build the foreign-toplevel client"
	fi
	if ! pkg-config --exists wayland-client; then
		skip_or_fail "no wayland-client to build the foreign-toplevel client"
	fi
	protocol="$root/protocols/wlr-foreign-toplevel-management-unstable-v1.xml"
	wayland-scanner client-header "$protocol" \
		"$workdir/wlr-foreign-toplevel-management-unstable-v1-client-protocol.h"
	wayland-scanner private-code "$protocol" \
		"$workdir/wlr-foreign-toplevel-management-unstable-v1-protocol.c"
	ft_client=$workdir/foreign-toplevel-client
	# shellcheck disable=SC2046 # pkg-config output is a word list on purpose
	if ! cc -std=c11 -Wall -Wextra -Wno-unused-parameter -I"$workdir" \
		-o "$ft_client" "$root/tests/foreign-toplevel-client.c" \
		"$workdir/wlr-foreign-toplevel-management-unstable-v1-protocol.c" \
		$(pkg-config --cflags --libs wayland-client) -lm; then
		echo "FAIL: the foreign-toplevel client would not compile" >&2
		exit 1
	fi
elif [ ! -x "$ft_client" ]; then
	echo "missing $ft_client — build the test clients first (scripts/integration.sh does)" >&2
	exit 2
fi

client=$workdir/fullscreen-client
# shellcheck disable=SC2046 # pkg-config output is a word list on purpose
if ! cc "$root/tests/xwayland-fullscreen-client.c" -o "$client" \
	$(pkg-config --cflags --libs x11); then
	# pkg-config above already gated the missing package, so the headers were
	# there and this is the C source (or the compiler) failing: a defect in
	# the tree, not a machine that cannot run the suite. A skip here hid a
	# broken test client outside strict mode.
	echo "FAIL: the X client would not compile" >&2
	exit 1
fi

# Off whatever session is already running: this starts its own compositor and
# must not join, or be joined to, the one the developer is sitting in.
unset WAYLAND_DISPLAY
mkdir -p "$workdir/runtime"
chmod 700 "$workdir/runtime"
export XDG_RUNTIME_DIR="$workdir/runtime"

status=0

# Helpers reading the watcher's output. Each line is
#   state activated=0 maximized=0 minimized=0 fullscreen=1
# and a field is one `name=value` token.
field_seen() {
	grep -qF -- "$2" "$1"
}

# field_before FILE EARLIER LATER — EARLIER appears on a line before LATER.
field_before() {
	awk -v earlier="$2" -v later="$3" '
		index($0, earlier) > 0 && !a { a = NR }
		index($0, later) > 0 && !b { b = NR }
		END { exit !(a && b && a < b) }
	' "$1"
}

# field_after FILE EARLIER LATER — LATER appears on a line after EARLIER.
field_after() {
	awk -v earlier="$2" -v later="$3" '
		index($0, earlier) > 0 && !a { a = NR }
		a && index($0, later) > 0 { ok = 1 }
		END { exit !(a && ok) }
	' "$1"
}

# case_met FILE EXPECT PRIOR AFTER — the watcher has published EXPECT, with
# PRIOR (when given) before it and AFTER (when given) after it.
case_met() {
	local file=$1 expect=$2 prior=$3 after=$4
	field_seen "$file" "$expect" || return 1
	if [ -n "$prior" ]; then
		field_before "$file" "$prior" "$expect" || return 1
	fi
	if [ -n "$after" ]; then
		field_after "$file" "$expect" "$after" || return 1
	fi
	return 0
}

# One phase: a compositor of its own, the watcher started before anything
# maps, and the X client in $1's shape. The watcher must publish $2 after the
# request, having published $3 first (the state the window started in) and
# $4 afterwards (the remove/toggle step) when those are given. Everything is
# torn down before the next phase starts its own.
run_case() {
	local mode=$1
	local expect=$2
	local prior=${3:-}
	local after=${4:-}
	local log=$workdir/viewport-$mode.log
	local watch=$workdir/watch-$mode.log
	local clog=$workdir/client-$mode.log
	local display= wd=

	"$viewport" --headless >"$log" 2>&1 &
	viewport_pid=$!
	for _ in $(seq 1 100); do
		kill -0 "$viewport_pid" 2>/dev/null || break
		wd=$(grep -o 'WAYLAND_DISPLAY=[A-Za-z0-9_-]*' "$log" | head -1 | cut -d= -f2)
		display=$(sed -n 's/.*Xwayland ready on \(:[0-9]*\).*/\1/p' "$log" | head -1)
		[ -n "$wd" ] && [ -n "$display" ] && break
		sleep 0.2
	done
	if [ -z "$wd" ] || [ -z "$display" ]; then
		echo "FAIL [$mode]: the compositor never came up (wayland=$wd x11=$display)" >&2
		tail -20 "$log" >&2
		return 1
	fi

	WAYLAND_DISPLAY=$wd "$ft_client" watch >"$watch" 2>&1 &
	watcher_pid=$!
	# The watcher prints nothing until a toplevel exists; the bind only needs
	# a moment before the window maps, which is the wait below.
	sleep 0.5

	DISPLAY=$display "$client" "$mode" >"$clog" 2>&1 &
	client_pid=$!
	for _ in $(seq 1 100); do
		grep -q '^mapped ' "$clog" 2>/dev/null && break
		kill -0 "$client_pid" 2>/dev/null || break
		sleep 0.1
	done

	# The prop shapes write three seconds after mapping and clear after five;
	# fifteen is generous on a loaded machine, and a compositor that never
	# answers fills the deadline and fails.
	local met=0
	for _ in $(seq 1 150); do
		if case_met "$watch" "$expect" "$prior" "$after"; then
			met=1
			break
		fi
		kill -0 "$viewport_pid" 2>/dev/null || break
		sleep 0.1
	done

	local ok=0
	if [ "$met" != 1 ]; then
		if ! field_seen "$watch" "$expect"; then
			echo "FAIL [$mode]: $expect was never published" >&2
		elif [ -n "$prior" ] && ! field_before "$watch" "$prior" "$expect"; then
			echo "FAIL [$mode]: $expect arrived without a $prior state before it" >&2
		elif [ -n "$after" ] && ! field_after "$watch" "$expect" "$after"; then
			echo "FAIL [$mode]: $after was never published after $expect" >&2
		else
			echo "FAIL [$mode]: the expected transition was not published" >&2
		fi
		echo "--- watcher ---" >&2
		cat "$watch" >&2
		echo "--- client ---" >&2
		cat "$clog" >&2
		echo "--- compositor (last 30) ---" >&2
		tail -30 "$log" >&2
	else
		echo "ok   [$mode]: the request was answered and published"
		sed 's/^/     /' "$watch"
		ok=1
	fi

	kill "$client_pid" "$watcher_pid" "$viewport_pid" 2>/dev/null
	wait 2>/dev/null
	client_pid=
	watcher_pid=
	viewport_pid=
	[ "$ok" = 1 ]
}

# One minimize phase: the client minimizes itself and then restores itself
# (`minimize-client` via WM_CHANGE_STATE, `minimize-prop` via a direct
# `_NET_WM_STATE_HIDDEN` write). Two things have to happen: the watcher
# publishes minimized=1 and later a focused (activated=1, minimized=0) state,
# and the X server names the window as its input focus again (`refocused`).
run_minimize_case() {
	local mode=$1
	local log=$workdir/viewport-$mode.log
	local watch=$workdir/watch-$mode.log
	local clog=$workdir/client-$mode.log
	local display= wd=

	"$viewport" --headless >"$log" 2>&1 &
	viewport_pid=$!
	for _ in $(seq 1 100); do
		kill -0 "$viewport_pid" 2>/dev/null || break
		wd=$(grep -o 'WAYLAND_DISPLAY=[A-Za-z0-9_-]*' "$log" | head -1 | cut -d= -f2)
		display=$(sed -n 's/.*Xwayland ready on \(:[0-9]*\).*/\1/p' "$log" | head -1)
		[ -n "$wd" ] && [ -n "$display" ] && break
		sleep 0.2
	done
	if [ -z "$wd" ] || [ -z "$display" ]; then
		echo "FAIL [$mode]: the compositor never came up (wayland=$wd x11=$display)" >&2
		tail -20 "$log" >&2
		return 1
	fi

	WAYLAND_DISPLAY=$wd "$ft_client" watch >"$watch" 2>&1 &
	watcher_pid=$!
	sleep 0.5

	DISPLAY=$display "$client" "$mode" >"$clog" 2>&1 &
	client_pid=$!

	local refocused=0 met=0
	for _ in $(seq 1 250); do
		if grep -q '^refocused' "$clog" 2>/dev/null; then
			refocused=1
		fi
		if awk '
			/minimized=1/ && !m { m = NR }
			m && NR > m && /minimized=0/ && /activated=1/ { ok = 1 }
			END { exit !(m && ok) }
		' "$watch" 2>/dev/null; then
			met=1
		fi
		if [ "$refocused" = 1 ] && [ "$met" = 1 ]; then
			break
		fi
		kill -0 "$viewport_pid" 2>/dev/null || break
		sleep 0.1
	done

	local ok=0
	if [ "$refocused" = 1 ] && [ "$met" = 1 ]; then
		echo "ok   [$mode]: the restore published minimized=0/activated=1 and refocused the window"
		sed 's/^/     /' "$watch"
		ok=1
	else
		if [ "$met" != 1 ]; then
			echo "FAIL [$mode]: the watcher never published minimized=1 then activated=1/minimized=0" >&2
		fi
		if [ "$refocused" != 1 ]; then
			echo "FAIL [$mode]: the X window never got the input focus back after restoring" >&2
		fi
		echo "--- watcher ---" >&2
		cat "$watch" >&2
		echo "--- client ---" >&2
		cat "$clog" >&2
		echo "--- compositor (last 30) ---" >&2
		tail -30 "$log" >&2
	fi

	kill "$client_pid" "$watcher_pid" "$viewport_pid" 2>/dev/null
	wait 2>/dev/null
	client_pid=
	watcher_pid=
	viewport_pid=
	[ "$ok" = 1 ]
}

run_case prop fullscreen=1 fullscreen=0 || status=1
run_case post fullscreen=1 || status=1
run_case maximize-prop maximized=1 maximized=0 maximized=0 || status=1
run_case maximize-client maximized=1 maximized=0 maximized=0 || status=1
run_minimize_case minimize-client || status=1
run_minimize_case minimize-prop || status=1

exit "$status"
