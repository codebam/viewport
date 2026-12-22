#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# What scripts/stall-watch.py refuses, and what the unit makes it say.
#
# The capture attaches a debugger to the compositor and writes the backtrace
# somewhere, so the two paths that decide what it reads and where it writes are
# the whole security boundary: a control socket anybody can create, a gdb
# anybody can replace, an output path that is a symlink. Every case below stops
# before a probe is sent or a unit is started — no compositor, no root and no
# systemd needed. The last group is the unit's own promise: a capture that
# cannot attach writes down why, rather than leaving an empty file that reads
# as a stall that never happened.
#
#   tests/stall-watch.test.sh
set -u

case "$0" in
*/*) here=${0%/*} ;;
*) here=. ;;
esac
root=$(cd "$here/.." && pwd)
. "$root/scripts/integration-run.sh"

script=$(realpath "$root/scripts/stall-watch.py")
flake="$root/flake.nix"
python=${PYTHON:-python3}
command -v "$python" >/dev/null 2>&1 ||
	skip_or_fail "no $python on PATH, so the stall-watch checks cannot run"
command -v id >/dev/null 2>&1 || skip_or_fail "no id on PATH"
uid=$(id -u)
runtime=/run/user/$uid
work=$(mktemp -d "$HOME/.stall-watch-test.XXXXXX")
sock=
link=
req=$runtime/viewport-stall-capture.request.json

cleanup() {
	[ -n "$sock" ] && rm -f "$sock"
	[ -n "$link" ] && rm -f "$link"
	rm -f "$req"
	rm -rf "$work"
}
trap cleanup EXIT

pass() { echo "ok: $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# run <args...> — exit status, with stdout and stderr in $work/out.
run() {
	"$python" "$script" "$@" >"$work/out" 2>&1
}

# A socket that exists, so the refusals below are about the path and not about
# the file being missing.
bind_socket() {
	"$python" - "$1" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sys.argv[1])
s.close()
PY
}

# The module has to start the script in the mode that expects the unit's
# capability, and grant that one capability and no other. Both are one careless
# edit away from being loosened, and neither shows up in a backtrace.
grep -q 'stall-watch.py} --inside-unit' "$flake" ||
	fail "flake.nix does not start the capture with --inside-unit"
grep -q 'AmbientCapabilities = \[ "CAP_SYS_PTRACE" \]' "$flake" ||
	fail "the capture unit does not grant CAP_SYS_PTRACE"
grep -q 'CapabilityBoundingSet = \[ "CAP_SYS_PTRACE" \]' "$flake" ||
	fail "the capture unit does not bound itself to CAP_SYS_PTRACE"
pass "the unit is started in unit mode with exactly CAP_SYS_PTRACE"

# A socket in /tmp is one any local user can create, and the reply used to
# follow it: whoever owned the socket chose which home the backtrace landed in.
if run --direct --socket /tmp/viewport-stall-watch-test.sock; then
	fail "a control socket in /tmp was accepted"
fi
grep -q "only accepted from" "$work/out" ||
	fail "the /tmp refusal does not say why: $(cat "$work/out")"
pass "a /tmp control socket is refused"

bind_socket "$work/viewport-elsewhere.sock"
if run --direct --socket "$work/viewport-elsewhere.sock"; then
	fail "a control socket outside /run/user was accepted"
fi
pass "a control socket outside the runtime directory is refused"

if [ ! -d "$runtime" ]; then
	skip_or_fail "$runtime does not exist, so the socket cases cannot run"
fi

# A symlink turns a path that looks like a socket into a path to anywhere.
bind_socket "$work/real.sock"
link=$runtime/viewport-stall-watch-link.sock
ln -sfn "$work/real.sock" "$link"
if run --direct --socket "$link"; then
	fail "a symlinked control socket was accepted"
fi
grep -q "symlink" "$work/out" ||
	fail "the symlink refusal does not say so: $(cat "$work/out")"
rm -f "$link"
link=
pass "a symlinked control socket is refused"

# A file with the right name is not a socket, and connecting to it would hang
# in connect(2) rather than fail.
link=$runtime/viewport-stall-watch-file.sock
: >"$link"
if run --direct --socket "$link"; then
	fail "a regular file was accepted as a control socket"
fi
grep -q "not a socket" "$work/out" ||
	fail "the non-socket refusal does not say so: $(cat "$work/out")"
rm -f "$link"
link=
pass "a regular file where a socket belongs is refused"

# From here on the socket is good, so the refusals are about what gets written.
sock=$runtime/viewport-stall-watch-test.sock
bind_socket "$sock"

# The old default was ~<socket owner>/viewport-stalls.txt, written as root with
# a plain open(..., "w"), which follows a symlink somebody else planted there.
victim=$work/victim.txt
: >"$victim"
ln -s "$victim" "$work/stalls.txt"
if run --direct --socket "$sock" --out "$work/stalls.txt"; then
	fail "a symlinked capture file was accepted"
fi
grep -q "symlink" "$work/out" ||
	fail "the output refusal does not say so: $(cat "$work/out")"
[ -s "$victim" ] && fail "the symlink target was written through"
pass "a symlinked capture file is refused and its target is untouched"

if run --direct --socket "$sock" --out /etc/viewport-stalls.txt; then
	fail "a capture file outside the user's home was accepted"
fi
grep -q "refusing output" "$work/out" ||
	fail "the containment refusal does not say so: $(cat "$work/out")"
pass "a capture file outside the state directory or home is refused"

# A backtrace can name documents, URLs and window titles, so the file is 0600
# and a file that is not is refused rather than adopted.
out=$work/stalls-rw.txt
: >"$out"
chmod 644 "$out"
if run --direct --socket "$sock" --out "$out"; then
	fail "a world-readable capture file was accepted"
fi
grep -q "not private" "$work/out" ||
	fail "the mode refusal does not say so: $(cat "$work/out")"
pass "a capture file other users can read is refused"

if run --direct --socket "$sock" --threshold 0; then
	fail "a zero threshold was accepted"
fi
grep -q "threshold" "$work/out" || fail "the threshold refusal does not say so"
pass "a threshold below the floor is refused"

# The unit's ExecStart= mode. Without the capability it has to say so in the
# file: an empty capture file is what both earlier versions produced, and it
# was read as "no stalls happened".
state=$work/state
mkdir -p "$state"
if STATE_DIRECTORY=$state "$python" "$script" --inside-unit --socket "$sock" \
	--out "$work/elsewhere.txt" >"$work/out" 2>&1; then
	fail "unit mode wrote outside its StateDirectory="
fi
grep -q "only writes inside" "$work/out" ||
	fail "the unit mode containment refusal does not say so"
pass "unit mode writes only in its StateDirectory="

# The launcher hands the unit its parameters in the runtime directory, because
# a template unit's ExecStart= cannot take them and systemd must never read a
# file a user controls as root. Unit mode has to pick them up, and refuse a
# request file that is not this user's private one.
printf '{"socket": "%s", "out": "%s", "threshold": 1.5}' \
	"$sock" "$state/from-request.txt" >"$req"
chmod 644 "$req"
if STATE_DIRECTORY=$state "$python" "$script" --inside-unit >"$work/out" 2>&1; then
	fail "a world-readable request file was accepted"
fi
grep -q "not private" "$work/out" ||
	fail "the request-file mode refusal does not say so: $(cat "$work/out")"
pass "a request file other users can read is refused"

rm -f "$req"
printf '{"socket": "%s", "out": "%s", "threshold": 1.5}' \
	"$sock" "$state/from-request.txt" >"$req"
chmod 600 "$req"
STATE_DIRECTORY=$state "$python" "$script" --inside-unit >"$work/out" 2>&1
grep -Fq "# socket $sock" "$state/from-request.txt" ||
	fail "unit mode ignored the socket in the request file"
pass "unit mode takes the launcher's socket, output and threshold from the request"

# And the promise the unit exists for: a capture that cannot attach writes down
# why, rather than leaving an empty file that reads as a stall that never
# happened.

cap=$("$python" -c 'print((int(open("/proc/self/status").read()
	.split("CapEff:")[1].split()[0], 16) >> 19) & 1)' 2>/dev/null || echo 1)
if [ "$cap" = 0 ]; then
	STATE_DIRECTORY=$state "$python" "$script" --inside-unit --socket "$sock" \
		--out "$state/stalls.txt" >"$work/out" 2>&1
	status=$?
	[ "$status" -eq 1 ] ||
		fail "unit mode without CAP_SYS_PTRACE exited $status, not 1"
	grep -q "no CAP_SYS_PTRACE" "$state/stalls.txt" ||
		fail "unit mode left no reason in the capture file: $(cat "$state/stalls.txt")"
	pass "unit mode without the capability writes why, instead of an empty file"
else
	skip_or_fail "this process already holds CAP_SYS_PTRACE, so the no-capability case cannot run"
fi

echo "all stall-watch refusals hold"
