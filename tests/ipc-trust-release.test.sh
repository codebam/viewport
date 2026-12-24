#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# A release build makes the trust-dependent suites skip, not fail.
#
# output-order, output-revert and workspace export VIEWPORT_IPC_TRUST_EXE so
# the python3 process driving the control socket is classified as trusted.
# Release builds refuse that variable (docs/ipc.md § Control-socket trust), and
# `scripts/integration.sh result/bin/viewport` is a documented invocation, so
# those suites have to recognise a release binary and skip (77) with the
# debug-build requirement named — not export the variable anyway and fail at
# the first privileged request as if the compositor were broken.
#
# The compositor under test is a stub that does what a release build does at
# startup as far as these suites can see: it publishes a control socket and a
# WAYLAND_DISPLAY, logs the refusal, and never logs the debug build's
# "trusting that executable". It creates no socket on purpose — a suite that
# skipped only after connecting would fail here rather than pass. The
# debug-like stub is the control: it logs the honour line and must not be
# mistaken for a release build, so the suites run past the check and fail on
# the missing socket (which is this test's proof that they proceeded).
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

stub=$work/compositor
cat >"$stub" <<'STUB'
#!/usr/bin/env bash
echo "control socket at $STUB_SOCKET" >&2
echo "WAYLAND_DISPLAY=wayland-stub" >&2
case "${STUB_TRUST:-refused}" in
honoured)
	echo "VIEWPORT_IPC_TRUST_EXE=${VIEWPORT_IPC_TRUST_EXE:-python3}: trusting that executable on the control socket (debug build only)" >&2
	;;
refused)
	echo "VIEWPORT_IPC_TRUST_EXE=${VIEWPORT_IPC_TRUST_EXE:-python3}: refused — release builds never trust an extra executable on the control socket; build a debug binary to use it" >&2
	;;
esac
# Outlive the suites' startup wait; their cleanup kills this by pid. `exec`
# keeps the pid the suite recorded.
exec sleep 60
STUB
chmod +x "$stub"

failures=0

# Both lines the stub prints are copies of what the compositor logs, and the
# shared helper greps for them. A debug test build can never execute the
# release branch, so without this the two halves could drift silently:
# rewording the real refusal would leave every suite skipping with "never
# reported honouring" while this test still passed on its own stub.
for phrase in \
	'trusting that executable' \
	'release builds never trust'; do
	if ! grep -q "$phrase" "$root/apps/artery/ipc/server.blood"; then
		echo "FAIL: apps/artery/ipc/server.blood no longer logs '$phrase'" >&2
		failures=$((failures + 1))
	fi
done

# workspace's second argument is its client; the other two suites ignore it,
# and it is never started because the skip comes first. It only has to be an
# executable file.
exe_bin=$(type -P cat)

# Run one suite against the stub with a chosen trust verdict.
run_suite() {
	local suite=$1 trust=$2
	local status=0 output
	output=$(STUB_SOCKET="$work/socket" STUB_TRUST="$trust" \
		"$root/tests/$suite.test.sh" "$stub" "$exe_bin" 2>&1) || status=$?
	printf '%s\n' "$output" >"$work/$suite-$trust.out"
	echo "$status"
}

check_skips() {
	local suite=$1 status output
	status=$(run_suite "$suite" refused)
	output=$(cat "$work/$suite-refused.out")
	if [ "$status" -ne 77 ]; then
		echo "FAIL: $suite exited $status against a release build, wanted 77 (skip)" >&2
		printf '%s\n' "$output" >&2
		failures=$((failures + 1))
		return
	fi
	if ! printf '%s\n' "$output" | grep -q '^SKIP:'; then
		echo "FAIL: $suite skipped without a SKIP: line saying why" >&2
		printf '%s\n' "$output" >&2
		failures=$((failures + 1))
		return
	fi
	if ! printf '%s\n' "$output" | grep -q 'debug build'; then
		echo "FAIL: $suite's skip does not name the debug build it needs" >&2
		printf '%s\n' "$output" >&2
		failures=$((failures + 1))
		return
	fi
	echo "ok: $suite skips against a release build, naming the debug build"
}

# The control: with a debug-style honour line the check passes, so the suite
# goes on to connect, finds no socket and fails. Exit 77 here would mean the
# detection is a blanket skip rather than a reading of the log.
check_proceeds() {
	local suite=$1 status output
	status=$(run_suite "$suite" honoured)
	output=$(cat "$work/$suite-honoured.out")
	if [ "$status" -eq 77 ]; then
		echo "FAIL: $suite skipped a compositor that honoured VIEWPORT_IPC_TRUST_EXE" >&2
		printf '%s\n' "$output" >&2
		failures=$((failures + 1))
		return
	fi
	echo "ok: $suite proceeds when the trust variable was honoured"
}

for suite in output-order output-revert workspace; do
	check_skips "$suite"
done
check_proceeds output-order

if [ "$failures" -ne 0 ]; then
	echo "FAIL: $failures release-build trust check(s)" >&2
	exit 1
fi
echo "all trust-dependent suites skip against a release build"
