# SPDX-License-Identifier: MIT
#
# Whether the compositor honoured VIEWPORT_IPC_TRUST_EXE, read from its
# startup log.
#
# Release builds refuse that variable (docs/ipc.md § Control-socket trust), so
# the suites that drive the control socket from python3 cannot run against
# one: they are a different executable from the compositor, and without the
# variable every connection is an untrusted same-user process. They used to
# export the variable and fail at their first privileged request, which reads
# as a broken compositor rather than the documented boundary. Now they ask
# this first and skip (77) with the debug-binary requirement named.
#
# Sourced, not executed: it defines a function and nothing else.

# Wait for the compositor to say which way it went. The line is written
# immediately after the "control socket at" line this file's callers already
# wait for, but a release build logs the refusal only when the variable is
# actually set, and a debug build whose canonicalize failed logs neither — so
# this waits rather than racing startup.
#
# Returns:
#   0  honoured — a debug build trusted the named executable
#   1  refused  — a release build said so
#   2  neither  — no verdict in the log (an older binary, or an unset or
#                 unresolvable VIEWPORT_IPC_TRUST_EXE)
ipc_trust_exe_verdict() {
	local log=$1
	local _
	for _ in $(seq 1 50); do
		if grep -q 'trusting that executable' "$log" 2>/dev/null; then
			return 0
		fi
		if grep -q 'release builds never trust' "$log" 2>/dev/null; then
			return 1
		fi
		sleep 0.1
	done
	return 2
}

# Exit 77 unless the compositor honoured VIEWPORT_IPC_TRUST_EXE, saying which
# build these suites need. Call it after the compositor is up and its log
# exists, before the first connection: the socket is open either way, it is
# only the privileges that differ.
#
# Under CI the caller is scripts/integration.sh, whose strict mode turns this
# skip into a failure — which is the point, since the CI job builds a debug
# binary and a skip there would mean the variable stopped working.
require_ipc_trust_exe() {
	local log=$1
	local verdict=0
	ipc_trust_exe_verdict "$log" || verdict=$?
	[ "$verdict" -eq 0 ] && return 0

	local why="the compositor never reported honouring VIEWPORT_IPC_TRUST_EXE"
	if [ "$verdict" -eq 1 ]; then
		why="this compositor is a release build, which refuses VIEWPORT_IPC_TRUST_EXE"
	fi
	{
		echo "SKIP: $why."
		echo "      This suite drives the control socket from python3, which a"
		echo "      release build classifies as an untrusted same-user process, so"
		echo "      every privileged request would be refused. Run it against a"
		echo "      debug build:"
		echo "          cargo build --bin viewport"
		echo "          scripts/integration.sh target/debug/viewport"
	} >&2
	exit 77
}
