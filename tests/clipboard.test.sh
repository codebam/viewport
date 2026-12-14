#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# The clipboard history, end to end.
#
# What is tested is the thing a clipboard manager exists for: copy something,
# close the program that copied it, and paste it anyway. A Wayland selection
# lives only as long as the client offering it, so that last step is the whole
# feature — and it cannot be checked in Rust, because it needs a real client
# offering a real selection and another one asking for it.
#
# wl-copy and wl-paste are those clients. The compositor is headless, so this
# needs no display.
#
#   tests/clipboard.test.sh target/debug/viewport
set -u

viewport=${1:-target/debug/viewport}
if [ ! -x "$viewport" ]; then
	echo "missing $viewport — build first" >&2
	exit 2
fi
viewport=$(realpath "$viewport")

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
skip_or_fail() {
	if strict_tests; then
		echo "FAIL: $1" >&2
		exit 1
	fi
	echo "SKIP: $1"
	exit 77
}

for tool in wl-copy wl-paste; do
	if ! command -v "$tool" >/dev/null; then
		skip_or_fail "no $tool to offer a selection with"
	fi
done

workdir=$(mktemp -d)
viewport_pid=
wl_copy_pids=()

# By PID, and a named one: pattern matching on "viewport" has killed a live
# session more than once and this runs on the same machine as one. The
# wl-copy owners below are tracked the same way — never by name.
cleanup() {
	local pid
	for pid in "${wl_copy_pids[@]+"${wl_copy_pids[@]}"}"; do
		kill "$pid" 2>/dev/null
		wait "$pid" 2>/dev/null
	done
	[ -n "$viewport_pid" ] && kill "$viewport_pid" 2>/dev/null
	[ -n "$viewport_pid" ] && wait "$viewport_pid" 2>/dev/null
	rm -rf "$workdir"
}
trap cleanup EXIT

# A private runtime directory, off whatever session is already running:
# the compositor's Wayland and control sockets live under
# XDG_RUNTIME_DIR, so sharing the developer's would let this test's
# sockets collide with — or be joined to — their live session.
mkdir -p "$workdir/runtime"
chmod 700 "$workdir/runtime"
export XDG_RUNTIME_DIR="$workdir/runtime"
unset WAYLAND_DISPLAY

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

# Offer a selection through a wl-copy this test owns by PID.
#
# --foreground keeps wl-copy in the PID we are handed ($! is the last
# command of the pipeline), where the default would fork a child we
# cannot name. Every owner spawned is tracked, so stopping them stops
# only this test's clients — never every wl-copy on the host, the
# developer's included. An earlier owner is left to the selection it
# loses, exactly as a forking wl-copy would be: killing it before its
# replacement is offered can lose the copy it was holding.
#
# The wait for the text to paste back is what keeps two copies in the
# order they were made. A forking wl-copy returns only once its child
# holds the selection, but a backgrounded --foreground one races the
# next copy: the second can be offered first, and the history then
# reads newest-first backwards.
stop_wl_copy() {
	local pid
	for pid in "${wl_copy_pids[@]+"${wl_copy_pids[@]}"}"; do
		kill "$pid" 2>/dev/null
		wait "$pid" 2>/dev/null
	done
	wl_copy_pids=()
}

copy_selection() {
	local text=$1 pasted=
	printf '%s' "$text" | wl-copy --foreground >/dev/null 2>&1 &
	wl_copy_pids+=($!)
	for _ in $(seq 1 50); do
		pasted=$(timeout 5 wl-paste --no-newline 2>/dev/null)
		[ "$pasted" = "$text" ] && break
		sleep 0.1
	done
}

start_viewport() {
	local config=$1 log=$2
	"$viewport" --headless --config "$config" >"$log" 2>&1 &
	viewport_pid=$!
	# Both lines, not the socket alone: the wayland socket's name arrives on
	# the log after the control socket's, and a caller that greps for it the
	# moment the control socket appears races the compositor's stdout. The
	# shell is what made the gap wide enough to lose — its spawn sits between
	# the two lines on a machine that has one.
	for _ in $(seq 1 100); do
		grep -q "control socket at" "$log" \
			&& grep -q "WAYLAND_DISPLAY=" "$log" && return 0
		kill -0 "$viewport_pid" 2>/dev/null || break
		sleep 0.1
	done
	echo "the compositor never opened its socket; its log:" >&2
	tail -20 "$log" >&2
	exit 2
}

# The history, as the shell would be handed it.
#
# Watched rather than replied to: the compositor answers `clipboard.query` by
# sending the history to everything on the socket, which is what a shell wants
# and what a subscriber sees.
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

# The tray is off in both runs: this test is about selections, and a watcher
# name claimed on a private bus is one more thing that can go wrong in it.
echo '{ "tray": false, "clipboard_history": 5 }' >"$workdir/on.json"
start_viewport "$workdir/on.json" "$workdir/on.log"
socket=$(grep -o "control socket at .*" "$workdir/on.log" | tail -1 | cut -d' ' -f4-)
display=$(grep -o 'WAYLAND_DISPLAY=[A-Za-z0-9_-]*' "$workdir/on.log" | head -1 | cut -d= -f2)
if [ -z "$socket" ] || [ -z "$display" ]; then
	echo "the compositor did not name its socket or its display" >&2
	exit 2
fi
export WAYLAND_DISPLAY="$display"

# wl-copy stays alive holding the selection, which is exactly what a real
# application does — and what makes the last check below mean something.
copy_selection 'the first thing'
copy_selection 'the second thing'
for _ in $(seq 1 50); do
	case "$(history_json)" in *'the second thing'*) break ;; esac
	sleep 0.1
done
entries=$(history_json)

check "what was copied reaches the history" yes \
	"$(case "$entries" in *'the first thing'*) echo yes ;; *) echo no ;; esac)"
check "and so does the next thing" yes \
	"$(case "$entries" in *'the second thing'*) echo yes ;; *) echo no ;; esac)"
# Newest first, which is the order a picker draws them in: the second copy has
# to appear before the first in the list.
check "newest first" yes \
	"$(case "$entries" in *'the second thing'*'the first thing'*) echo yes ;; *) echo no ;; esac)"

# The point of the whole thing: the clients that offered these selections are
# gone, and the older entry can still be pasted.
stop_wl_copy
sleep 0.3
id=$(printf '%s' "$entries" | tr '{' '\n' | grep 'the first thing' |
	grep -o '"id":[0-9]*' | head -1 | cut -d: -f2)
check "the older entry is still named by an id" yes \
	"$([ -n "$id" ] && echo yes || echo no)"
"$viewport" msg --socket "$socket" -t clipboard.paste --id "${id:-0}" >/dev/null 2>&1
pasted=$(timeout 5 wl-paste --no-newline 2>/dev/null)
check "and pasting it works with the application that copied it gone" \
	"the first thing" "$pasted"

# And it becomes the newest thing, as it does in every clipboard manager: the
# next paste finds what was just chosen.
entries=$(history_json)
check "the entry that was pasted is now the newest" yes \
	"$(case "$entries" in *'the first thing'*'the second thing'*) echo yes ;; *) echo no ;; esac)"

# Forgetting everything, which is what somebody asks for after copying a
# password.
"$viewport" msg --socket "$socket" -t clipboard.forget >/dev/null 2>&1
entries=$(history_json)
check "forgetting empties the history" no \
	"$(case "$entries" in *'the second thing'*) echo yes ;; *) echo no ;; esac)"

# Forgetting is about the clipboard and not only about the list. What the
# compositor was offering a moment ago was the entry that was just pasted, and
# an offer whose text is gone is not an empty clipboard — it is one that still
# looks real: `wl-paste --list-types` lists every text type it can answer, and
# the transfer then reads zero bytes. A clipboard manager that forgot a
# password has to withdraw the offer, or the next paste finds a selection that
# claims to be text and hands the application nothing.
types=
for _ in $(seq 1 50); do
	types=$(timeout 5 wl-paste --list-types 2>/dev/null)
	[ -z "$types" ] && break
	sleep 0.1
done
check "forgetting withdraws the offer rather than leaving one with no data" "" "$types"
check "so nothing pastes" "" "$(timeout 5 wl-paste --no-newline 2>/dev/null)"

# And the clipboard still works afterwards, because forgetting is not a
# one-way door: the next copy is offered and pasted like any other.
copy_selection 'after forgetting'
pasted=
for _ in $(seq 1 50); do
	pasted=$(timeout 5 wl-paste --no-newline 2>/dev/null)
	[ "$pasted" = 'after forgetting' ] && break
	sleep 0.1
done
check "and a copy made after it is what clients paste" 'after forgetting' "$pasted"

kill "$viewport_pid" 2>/dev/null
wait "$viewport_pid" 2>/dev/null
viewport_pid=

# ---------------------------------------------------------------------------
# And turned off, which is a session that would rather run cliphist — or one
# that does not want a copy of every password that passes through the
# clipboard.
# ---------------------------------------------------------------------------
echo '{ "tray": false, "clipboard_history": 0 }' >"$workdir/off.json"
start_viewport "$workdir/off.json" "$workdir/off.log"
socket=$(grep -o "control socket at .*" "$workdir/off.log" | tail -1 | cut -d' ' -f4-)
display=$(grep -o 'WAYLAND_DISPLAY=[A-Za-z0-9_-]*' "$workdir/off.log" | head -1 | cut -d= -f2)
export WAYLAND_DISPLAY="$display"

copy_selection 'not remembered'
sleep 0.5
check "a history of zero keeps nothing" no \
	"$(case "$(history_json)" in *'not remembered'*) echo yes ;; *) echo no ;; esac)"
# And the clipboard itself still works, because none of this touches it.
check "but the clipboard itself is untouched" "not remembered" \
	"$(timeout 5 wl-paste --no-newline 2>/dev/null)"
stop_wl_copy

if [ "$failures" -ne 0 ]; then
	echo "$failures check(s) failed; the compositor's log:" >&2
	tail -30 "$workdir/on.log" >&2
	exit 1
fi
echo "all clipboard checks passed"
