#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# The clipboard crosses between the two protocols, in both directions.
#
# The clipboard is one selection spoken by two protocols: Wayland clients take
# it through `wl_data_device`, X11 clients through the X server, and Xwayland is
# the bridge — but only once the compositor has told it what the Wayland side is
# offering and that it now owns the X11 selection. Nothing else takes the X11
# CLIPBOARD on its behalf. Without that, a copy made in a Wayland client leaves
# the X11 clipboard owned by nobody, and pasting into Steam, a browser or an X
# terminal reads nothing at all.
#
# The other direction is the same story backwards, and it is not the same code:
# an X client owns the X11 selection itself, and the compositor is the only
# thing that can translate that into an offer a Wayland client can paste from.
# So both are checked, with `wl-paste` on one side and an X11 client on the
# other. A fix that broke one half while adding the other would fail here.
#
# Forgetting is checked at the seam a history introduces: after a paste out of
# the history the compositor owns the clipboard, and when somebody forgets what
# it is offering, the offer has to be withdrawn in both protocols. An owner
# that answers with zero bytes is not the same thing as no selection at all —
# X11 applications read the first as an empty clipboard and the second as "fall
# back to what you would do without one" — so the X11 owner is asked for by
# name rather than inferred from a paste.
#
# Skips rather than fails where there is no libX11 or no Xwayland, exactly as
# tests/xwayland-focus.test.sh does: the suite is deliberately buildable
# without X11 and this is not the test to make it a requirement.
#
#   tests/xwayland-clipboard.test.sh build/viewport
set -u

viewport=${1:-build/viewport}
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
if ! command -v wl-copy >/dev/null 2>&1 || ! command -v wl-paste >/dev/null 2>&1; then
	skip_or_fail "no wl-clipboard to offer a selection with"
fi

root=$(cd "$(dirname "$0")/.." && pwd)
workdir=$(mktemp -d)
viewport_pid=

cleanup() {
	if [ -n "${client_pid:-}" ] && kill -0 "$client_pid" 2>/dev/null; then
		kill "$client_pid" 2>/dev/null
		wait "$client_pid" 2>/dev/null
	fi
	if [ -n "${copy_client:-}" ] && kill -0 "$copy_client" 2>/dev/null; then
		kill "$copy_client" 2>/dev/null
		wait "$copy_client" 2>/dev/null
	fi
	if [ -n "$viewport_pid" ] && kill -0 "$viewport_pid" 2>/dev/null; then
		kill "$viewport_pid" 2>/dev/null
		wait "$viewport_pid" 2>/dev/null
	fi
	rm -rf "$workdir"
}
trap cleanup EXIT

client=$workdir/clipboard-client
# shellcheck disable=SC2046 # pkg-config output is a word list on purpose
if ! cc "$root/tests/xwayland-clipboard-client.c" -o "$client" $(pkg-config --cflags --libs x11); then
	# pkg-config above already gated the missing package, so the headers were
	# there and this is the C source (or the compiler) failing: a defect in
	# the tree, not a machine that cannot run the suite. A skip here hid a
	# broken test client outside strict mode.
	echo "FAIL: the X client would not compile" >&2
	exit 1
fi

export XDG_RUNTIME_DIR="$workdir/runtime"
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
export XDG_STATE_HOME="$workdir/state"
export XDG_CONFIG_HOME="$workdir/config"
mkdir -p "$XDG_STATE_HOME" "$XDG_CONFIG_HOME"

log=$workdir/viewport.log
socket=$workdir/control.sock
"$viewport" --headless --width 1920 --height 1080 --socket "$socket" >"$log" 2>&1 &
viewport_pid=$!

display=
wayland_display=
for _ in $(seq 1 100); do
	if ! kill -0 "$viewport_pid" 2>/dev/null; then
		echo "the compositor exited before Xwayland was up" >&2
		cat "$log" >&2
		exit 1
	fi
	display=$(sed -n 's/.*Xwayland ready on \(:[0-9]*\).*/\1/p' "$log" | head -1)
	wayland_display=$(sed -n 's/.*WAYLAND_DISPLAY=\([A-Za-z0-9_-]*\).*/\1/p' "$log" | head -1)
	if [ -n "$display" ] && [ -n "$wayland_display" ]; then
		break
	fi
	sleep 0.2
done
if [ -z "$display" ] || [ -z "$wayland_display" ]; then
	echo "the compositor never named an X display and a Wayland one" >&2
	cat "$log" >&2
	exit 1
fi

export WAYLAND_DISPLAY="$wayland_display"

failures=0
check() {
	local what=$1 expected=$2 got=$3
	if [ "$expected" = "$got" ]; then
		echo "ok: $what"
	else
		echo "FAIL: $what — wanted '$expected', got '$got'" >&2
		failures=$((failures + 1))
	fi
}

# What Wayland clients paste, empty when there is nothing to paste.
wayland_paste() {
	timeout 5 wl-paste --no-newline 2>/dev/null
}

# The mime types the compositor is offering to Wayland clients, one per line,
# empty when it is offering nothing at all.
wayland_types() {
	timeout 5 wl-paste --list-types 2>/dev/null | tr -d '\r'
}

# The clipboard history, as the shell would be handed it.
history_json() {
	"$viewport" msg --socket "$socket" --timeout 0 -t subscribe clipboard.history \
		>"$workdir/history.json" 2>&1 &
	local watcher=$!
	sleep 0.3
	"$viewport" msg --socket "$socket" -t clipboard.query >/dev/null 2>&1
	sleep 0.4
	kill "$watcher" 2>/dev/null
	wait "$watcher" 2>/dev/null
	grep '"clipboard.history"' "$workdir/history.json" | tail -1
}

# Wait for the window named `title` to become a view; empty on failure.
wait_view() {
	local title=$1 id=
	for _ in $(seq 1 100); do
		id=$("$viewport" msg --socket "$socket" -t view.query 2>/dev/null \
			| grep "\"title\":\"$title\"" \
			| sed -n 's/.*"id":\([0-9]*\).*/\1/p' | head -1)
		[ -n "$id" ] && break
		sleep 0.1
	done
	printf '%s' "$id"
}

# Wait until the window named `title` is no longer a view.
#
# The paste client is called more than once and always under one title, so a
# check that only matched the title could hand back the window of the client
# that has just exited: the compositor unmaps it a moment after the process
# goes away, not with it.
wait_view_gone() {
	local title=$1
	for _ in $(seq 1 100); do
		"$viewport" msg --socket "$socket" -t view.query 2>/dev/null \
			| grep -q "\"title\":\"$title\"" || return 0
		sleep 0.1
	done
	return 1
}

# Place a view on screen, which is what maps its X window.
#
# Whose welcome the input focus turns out to be is not this test's subject — the
# shell focuses every new window on open (data/shell/windows.js) and the
# built-in fallback focuses a waiting window at its 2500ms tick, and CI's runner
# cannot keep a shell alive at all — so a client that needs the focus gets it
# sent here too, after the placement. Placement first because a focus without
# one is what a dying shell leaves behind: the seat and the X server both name
# the window while `allow_selection_access` walks the space and finds nothing
# mapped there yet.
place_view() {
	"$viewport" msg --socket "$socket" -t view.layout --id "$1" \
		--x 100 --y 100 --width 400 --height 300 >/dev/null 2>&1
	sleep 0.2
}

# Who owns the X11 CLIPBOARD: an owner's window id, or "none".
#
# Asked repeatedly rather than once: Xwayland forwards the compositor's claim
# to the X server on its own connection, which it flushes while it has events
# to handle, so a claim made while no X client was around can become visible
# only when one connects. Converging on the answer is the honest way to read it.
x_owner() {
	local got=
	for _ in $(seq 1 20); do
		got=$(DISPLAY="$display" timeout 10 "$client" --owner 2>/dev/null)
		[ "$got" = none ] && break
		[ -z "$got" ] && break
		sleep 0.1
	done
	printf '%s' "$got"
}

# ---------------------------------------------------------------------------
# A copy made in a Wayland client is what X11 applications paste.
# ---------------------------------------------------------------------------
printf 'copied in a wayland client' | wl-copy

# Watched rather than assumed: `wl-copy` forks and the child is the owner, so
# the selection exists a moment after the command returns.
pasted=
for _ in $(seq 1 50); do
	pasted=$(wayland_paste)
	[ "$pasted" = 'copied in a wayland client' ] && break
	sleep 0.1
done

check "a Wayland client's copy is what Wayland clients paste" \
	"copied in a wayland client" "$pasted"

DISPLAY="$display" timeout 30 "$client" >"$workdir/x-paste.out" 2>"$workdir/client.err" &
client_pid=$!
view_id=$(wait_view viewport-clipboard-test)
if [ -z "$view_id" ]; then
	echo "the X window never became a view" >&2
	kill "$client_pid" 2>/dev/null
	wait "$client_pid" 2>/dev/null
	client_pid=
	tail -20 "$log" >&2
	exit 1
fi
place_view "$view_id"
"$viewport" msg --socket "$socket" -t view.focus --id "$view_id" >/dev/null 2>&1

wait "$client_pid"
x_status=$?
client_pid=
x_pasted=$(cat "$workdir/x-paste.out")
if [ "$x_status" -ne 0 ]; then
	echo "FAIL: the X11 client could not paste — $(cat "$workdir/client.err")" >&2
	failures=$((failures + 1))
else
	check "and what X11 clients paste" "copied in a wayland client" "$x_pasted"
fi

# ---------------------------------------------------------------------------
# And the other direction: a copy made in an X11 client is what Wayland
# clients paste. The X client owns the X11 selection itself here, so the offer
# Wayland clients see exists only because the compositor re-advertised it.
# ---------------------------------------------------------------------------
DISPLAY="$display" timeout 60 "$client" --copy 'copied in an x client' \
	>"$workdir/x-copy.out" 2>"$workdir/x-copy.err" &
client_pid=$!
view_id=$(wait_view viewport-clipboard-copy-test)
if [ -z "$view_id" ]; then
	echo "the copying X window never became a view" >&2
	tail -20 "$log" >&2
	exit 1
fi
place_view "$view_id"
# No focus: an X client that copies needs none, and neither does a Wayland
# client pasting from what the bridge advertised. Only an X client reading a
# selection it does not own is gated that way.
for _ in $(seq 1 100); do
	grep -q owning "$workdir/x-copy.out" && break
	sleep 0.1
done

x_copied=
for _ in $(seq 1 50); do
	x_copied=$(wayland_paste)
	[ "$x_copied" = 'copied in an x client' ] && break
	sleep 0.1
done
check "a copy made in an X11 client is what Wayland clients paste" \
	'copied in an x client' "$x_copied"

# ---------------------------------------------------------------------------
# The selection lives only as long as its owner does, so the offer Wayland
# clients were shown has to go with the X client that made it. An offer left
# behind answers nothing, which is worse than no offer at all.
# ---------------------------------------------------------------------------
kill "$client_pid" 2>/dev/null
wait "$client_pid" 2>/dev/null
client_pid=
cleared=
for _ in $(seq 1 50); do
	cleared=$(wayland_types)
	[ -z "$cleared" ] && break
	sleep 0.1
done
check "the offer goes away with the X client that made it" "" "$cleared"

# ---------------------------------------------------------------------------
# Forgetting what the compositor is offering, with an X11 application as the
# witness.
#
# A paste out of the history makes the compositor the owner of the clipboard,
# and Xwayland holds the X11 selection on its behalf — that is what makes the
# same paste reach an X11 application at all. Forgetting the entry then has to
# take the offer back rather than leave it advertising text it no longer has:
# an offer that answers with zero bytes is not an empty clipboard, it is one
# that looks real to the application asking.
# ---------------------------------------------------------------------------
printf 'the thing to forget' | wl-copy --foreground >/dev/null 2>&1 &
copy_client=$!
entries=
for _ in $(seq 1 50); do
	entries=$(history_json)
	case "$entries" in *'the thing to forget'*) break ;; esac
	sleep 0.1
done
id=$(printf '%s' "$entries" | tr '{' '\n' | grep 'the thing to forget' |
	grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
check "the copy is in the history to be pasted" yes \
	"$([ -n "$id" ] && echo yes || echo no)"

"$viewport" msg --socket "$socket" -t clipboard.paste --id "${id:-0}" >/dev/null 2>&1
check "and Wayland clients paste what it is offering" 'the thing to forget' \
	"$(wayland_paste)"

# The same paste, from an X11 application. It is a different road to the same
# text — the compositor answers it over the X connection rather than off
# wl_data_device — and it is the road that used to hand an X11 application
# nothing at all, because the compositor asked the seat for a client selection
# while it was the selection's owner itself.
wait_view_gone viewport-clipboard-test
DISPLAY="$display" timeout 30 "$client" >"$workdir/x-history.out" 2>"$workdir/x-history.err" &
client_pid=$!
view_id=$(wait_view viewport-clipboard-test)
if [ -z "$view_id" ]; then
	echo "the pasting X window never became a view" >&2
	tail -20 "$log" >&2
	exit 1
fi
place_view "$view_id"
"$viewport" msg --socket "$socket" -t view.focus --id "$view_id" >/dev/null 2>&1
wait "$client_pid"
history_status=$?
client_pid=
if [ "$history_status" -ne 0 ]; then
	echo "FAIL: an X11 application could not paste the history entry — $(cat "$workdir/x-history.err")" >&2
	failures=$((failures + 1))
else
	check "an X11 application pastes the entry out of the history" \
		'the thing to forget' "$(cat "$workdir/x-history.out")"
fi

"$viewport" msg --socket "$socket" -t clipboard.forget >/dev/null 2>&1
forgotten=
for _ in $(seq 1 50); do
	forgotten=$(wayland_types)
	[ -z "$forgotten" ] && break
	sleep 0.1
done
check "forgetting withdraws the offer Wayland clients see" "" "$forgotten"
check "so nothing pastes" "" "$(wayland_paste)"
check "and leaves the X11 clipboard with no owner" none "$(x_owner)"

# The paste that matters most: after a password has been forgotten, an X11
# application asking for the clipboard must find no selection. Exit 1 is the X
# client saying the request was refused or answered with nothing; exit 0 would
# mean it read something, and the only thing there was to read is what somebody
# just asked to forget.
wait_view_gone viewport-clipboard-test
DISPLAY="$display" timeout 30 "$client" >"$workdir/x-after.out" 2>"$workdir/x-after.err" &
client_pid=$!
view_id=$(wait_view viewport-clipboard-test)
if [ -z "$view_id" ]; then
	echo "the pasting X window never became a view" >&2
	tail -20 "$log" >&2
	exit 1
fi
place_view "$view_id"
"$viewport" msg --socket "$socket" -t view.focus --id "$view_id" >/dev/null 2>&1
wait "$client_pid"
after_status=$?
client_pid=
check "and an X11 paste after forgetting finds nothing" 1 "$after_status"
check "with nothing on its stdout" "" "$(cat "$workdir/x-after.out")"

if [ "$failures" -eq 0 ]; then
	echo "PASS: the clipboard crosses both ways"
	exit 0
fi
echo "$failures check(s) failed; the compositor's log:" >&2
tail -30 "$log" >&2
exit 1
