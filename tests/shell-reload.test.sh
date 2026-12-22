#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# The one wire event only a file save can reach.
#
# `shell.reload` tells a running shell to throw its document away and load it
# again. It is emitted from `reload_shells`, which has two ways in: the
# configured reload chord, which nothing on the control socket can press, and
# the `--watch-shell` inotify watch settling after a save. The chord is matched
# inside the real input path, so the watcher is the only trigger a headless
# test can drive — and the event is only announced when a shell is actually
# attached (`shell_clients` non-empty). The shell here is a python stub named
# through `VIEWPORT_SHELL_BIN`, the seam `tests/shell-stop.test.sh` already
# uses: it holds the control socket open long enough for the reload to be
# announced to somebody.
#
# Saving is what an editor does: write beside the page, rename over it. The
# watch is on the directory, the rename is a MOVED_TO of `index.html`, and
# after the settle delay the event has to reach a subscriber on the control
# socket within five seconds.
#
#   tests/shell-reload.test.sh target/debug/viewport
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
# prevent. Mirrors tests/shell-stop.test.sh and tests/view-ipc.test.sh.
# VIEWPORT_STRICT_TESTS=0 forces the old skip under CI.
skip_or_fail() {
	if strict_tests; then
		echo "FAIL: $1" >&2
		exit 1
	fi
	echo "SKIP: $1"
	exit 77
}

if ! command -v python3 >/dev/null; then
	skip_or_fail "no python3 to stand in for the shell"
fi

workdir=$(mktemp -d)
viewport_pid=
sub_pid=

# By PID, and only the processes this test started: pattern matching on
# "viewport" has killed a live session more than once and this runs on the
# same machine as one.
cleanup() {
	[ -n "$sub_pid" ] && kill "$sub_pid" 2>/dev/null
	if [ -n "$viewport_pid" ] && kill -0 "$viewport_pid" 2>/dev/null; then
		kill -TERM "$viewport_pid" 2>/dev/null
		for _ in $(seq 20); do
			kill -0 "$viewport_pid" 2>/dev/null || break
			sleep 0.1
		done
		kill -KILL "$viewport_pid" 2>/dev/null
	fi
	[ -n "$viewport_pid" ] && wait "$viewport_pid" 2>/dev/null
	[ -n "$sub_pid" ] && wait "$sub_pid" 2>/dev/null
	if [ -f "$workdir/stub.pid" ]; then
		local stub_pid
		stub_pid=$(cat "$workdir/stub.pid" 2>/dev/null)
		[ -n "$stub_pid" ] && kill "$stub_pid" 2>/dev/null
	fi
	rm -rf "$workdir"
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

# Nothing under the real session: own runtime/state/config/cache/data, no
# inherited display, and an explicit control socket in the work directory.
unset WAYLAND_DISPLAY
export XDG_RUNTIME_DIR="$workdir/run"
export XDG_STATE_HOME="$workdir/state"
export XDG_CONFIG_HOME="$workdir/config"
export XDG_CACHE_HOME="$workdir/cache"
export XDG_DATA_HOME="$workdir/data"
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME" \
	"$XDG_CACHE_HOME" "$XDG_DATA_HOME"
chmod 700 "$XDG_RUNTIME_DIR"

shell_dir="$workdir/shell"
mkdir -p "$shell_dir"
printf '<!doctype html>\n<meta charset="utf-8">\n<title>shell-reload before</title>\n' \
	>"$shell_dir/index.html"

config="$workdir/config.json"
printf '{ "layout": "tiling", "tray": false, "idle": {} }\n' >"$config"

# The stub shell.
#
# It does what every out-of-process backend does first — connect the control
# socket — and then holds the connection until the compositor closes it. That
# is enough for `shell_clients` to be non-empty, which is the condition
# `reload_shells` checks before announcing `shell.reload`.
stub_pid_file="$workdir/stub.pid"
cat >"$workdir/stub.py" <<'PY'
import os
import signal
import socket
import sys

out = os.environ["SHELL_STUB_OUT"]

with open(os.environ["SHELL_STUB_PID"], "w") as f:
    f.write(str(os.getpid()))


def record(line):
    with open(out, "a") as f:
        f.write(line + "\n")
        f.flush()


def on_term(_signum, _frame):
    record("sigterm")
    sys.exit(0)


signal.signal(signal.SIGTERM, on_term)

control = socket.socket(socket.AF_UNIX)
control.connect(os.environ["VIEWPORT_IPC_SOCKET"])
record("connected")

while True:
    if not control.recv(4096):
        break

record("socket-closed")
PY
# The stub is spawned directly, so it has to be executable and carry its own
# interpreter line.
sed -i '1i #!/usr/bin/env python3' "$workdir/stub.py"
chmod +x "$workdir/stub.py"

socket="$workdir/control.sock"
log="$workdir/viewport.log"
stub_out="$workdir/stub.out"
: >"$stub_out"

SHELL_STUB_OUT="$stub_out" \
	SHELL_STUB_PID="$stub_pid_file" \
	VIEWPORT_SHELL_BIN="$workdir/stub.py" \
	VIEWPORT_LOG="${VIEWPORT_LOG:-viewport=debug}" \
	"$viewport" --headless --socket "$socket" --config "$config" \
	--watch-shell --url "file://$shell_dir/index.html" >"$log" 2>&1 &
viewport_pid=$!

wait_for() {
	local file=$1 needle=$2 tries=${3:-150}
	for _ in $(seq 1 "$tries"); do
		if grep -q -- "$needle" "$file" 2>/dev/null; then
			return 0
		fi
		kill -0 "$viewport_pid" 2>/dev/null || return 1
		sleep 0.1
	done
	return 1
}

if ! wait_for "$log" "for shell changes"; then
	echo "FAIL the shell watch never started" >&2
	tail -20 "$log" >&2
	exit 2
fi
echo "ok: the watched shell directory is being watched for changes"

if ! wait_for "$stub_out" "connected"; then
	echo "FAIL the stub shell never connected to the control socket" >&2
	tail -20 "$log" >&2
	exit 2
fi
echo "ok: the stub shell is attached, so shell_clients is not empty"

# Listening before the save, or the event is emitted into a socket nobody is
# reading and the test races its own trigger.
sub_out="$workdir/subscribe.jsonl"
"$viewport" msg --socket "$socket" --timeout 0 -t subscribe shell.reload \
	>"$sub_out" 2>"$workdir/subscribe.err" &
sub_pid=$!
sleep 0.5

check "nothing is announced before the watched file changes" no \
	"$([ -s "$sub_out" ] && echo yes || echo no)"

# An editor's save: a temporary file beside the page, renamed over it. The
# temporary name is not an asset, so only the MOVED_TO of `index.html` is
# worth reloading for.
printf '<!doctype html>\n<meta charset="utf-8">\n<title>shell-reload after</title>\n' \
	>"$shell_dir/index.html.tmp"
mv "$shell_dir/index.html.tmp" "$shell_dir/index.html"

seen=no
for _ in $(seq 1 50); do
	if grep -q '"type":"shell.reload"' "$sub_out" 2>/dev/null; then
		seen=yes
		break
	fi
	kill -0 "$viewport_pid" 2>/dev/null || break
	kill -0 "$sub_pid" 2>/dev/null || break
	sleep 0.1
done
check "an atomic save of the watched page emits shell.reload within 5s" yes "$seen"
check "and the log names the settled reload" yes \
	"$(grep -q "the shell's files changed: reloading" "$log" && echo yes || echo no)"

kill "$sub_pid" 2>/dev/null
wait "$sub_pid" 2>/dev/null
sub_pid=

if [ "$failures" -ne 0 ]; then
	echo "$failures check(s) failed; the compositor's log:" >&2
	tail -30 "$log" >&2
	echo "the subscriber:" >&2
	tail -20 "$workdir/subscribe.err" >&2
	exit 1
fi
echo "all shell-reload checks passed"
