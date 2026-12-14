#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# The verdict scripts/integration.sh gives a suite's exit status, tested
# without a compositor: whether 77 is a skip or a failure, and which skips the
# VIEWPORT_RULE_TEST_SKIP_SHELL opt-out is allowed to excuse.
#
# The policy lives in scripts/integration-run.sh, which the script itself
# sources, so this drives the real code. What is pinned here:
#
#   * outside strict mode, 77 is a skip and does not fail the run;
#   * under VIEWPORT_STRICT_TESTS or CI, 77 is a failure — except
#     window-rule-blur while VIEWPORT_RULE_TEST_SKIP_SHELL is set;
#   * the flag exempts nothing else: another suite's exit-77 fails under CI
#     even while it is set, which is the hole this closes;
#   * an explicit VIEWPORT_STRICT_TESTS=0/false wins over CI, both in this
#     runner and in a suite's own strict_tests;
#   * 0 passes and any other status fails.
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/integration-run.sh"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

# Nothing in the caller's environment decides a case: each one sets exactly the
# variables it is about.
clean_env() {
	unset CI VIEWPORT_STRICT_TESTS VIEWPORT_RULE_TEST_SKIP_SHELL
}

# Run one suite with a chosen exit status and check the verdict line and the
# run's failed flag. `bash -c` so run() has a real command to wrap in `timeout`
# whether or not GNU timeout is installed. Output goes through a file, not a
# command substitution: `failed` is the caller's variable and a subshell would
# swallow it.
check() {
	local what=$1 want=$2 want_failed=$3 name=$4 status=$5
	failed=0
	run "$name" bash -c "exit $status" >"$work/verdict" 2>&1
	local output
	output=$(cat "$work/verdict")
	if [ "$failed" -ne "$want_failed" ]; then
		echo "FAIL: $what — failed=$failed, wanted $want_failed" >&2
		printf '%s\n' "$output" >&2
		failures=$((failures + 1))
		return
	fi
	if ! printf '%s\n' "$output" | grep -q "^=== $name: $want"; then
		echo "FAIL: $what — no '=== $name: $want' verdict" >&2
		printf '%s\n' "$output" >&2
		failures=$((failures + 1))
		return
	fi
	if [ "$want" = "FAIL" ] && [ "$status" -eq 77 ] && ! printf '%s\n' "$output" | grep -q "skipped under VIEWPORT_STRICT_TESTS/CI"; then
		echo "FAIL: $what — the failure does not say why the skip was not allowed" >&2
		printf '%s\n' "$output" >&2
		failures=$((failures + 1))
		return
	fi
	echo "ok: $what"
}

clean_env
check "exit 0 passes" pass 0 clipboard 0
check "exit 77 skips outside strict mode" skipped 0 clipboard 77
check "exit 1 fails" FAIL 1 clipboard 1

# CI is strict by itself, with no VIEWPORT_STRICT_TESTS in sight.
clean_env
export CI=1
check "under CI, exit 77 fails" FAIL 1 clipboard 77
check "under CI, a pass still passes" pass 0 clipboard 0

# The shell opt-out is real, and it is the only one.
clean_env
export CI=1 VIEWPORT_RULE_TEST_SKIP_SHELL=1
check "under CI, window-rule-blur may skip" skipped 0 window-rule-blur 77
check "under CI, the shell opt-out excuses nothing else" FAIL 1 clipboard 77
check "under CI, the shell opt-out does not excuse output-order" FAIL 1 output-order 77
clean_env
export VIEWPORT_RULE_TEST_SKIP_SHELL=1
check "outside strict mode, the shell opt-out is not needed" skipped 0 clipboard 77

# An explicit operator value wins over CI's default, in both directions.
clean_env
export CI=1 VIEWPORT_STRICT_TESTS=0
check "explicit VIEWPORT_STRICT_TESTS=0 beats CI" skipped 0 clipboard 77
clean_env
export CI=1 VIEWPORT_STRICT_TESTS=false
check "explicit VIEWPORT_STRICT_TESTS=false beats CI" skipped 0 clipboard 77
clean_env
export VIEWPORT_STRICT_TESTS=1
check "explicit VIEWPORT_STRICT_TESTS=1 is strict without CI" FAIL 1 clipboard 77

# The suites carry their own copy of strict_tests so each runs standalone, so
# the opt-out is exercised through a real one: clipboard.test.sh skips for a
# missing wl-copy/wl-paste before it ever starts a compositor.
mkdir -p "$work/bin"
for tool in realpath mktemp; do
	if path=$(command -v "$tool"); then
		ln -s "$path" "$work/bin/$tool"
	fi
done
bash_bin=$(command -v bash)
# The suites only need the path to be an executable file; `true` itself is a
# bash builtin, so `command -v` is no help. Any real binary will do because the
# skip happens before the compositor is started.
exe_bin=$(type -P cat)
suite() {
	local want=$1 what=$2
	shift 2
	local status=0
	env -i PATH="$work/bin" "$@" "$bash_bin" "$root/tests/clipboard.test.sh" "$exe_bin" \
		>/dev/null 2>&1 || status=$?
	if [ "$status" -ne "$want" ]; then
		echo "FAIL: $what — clipboard.test.sh exited $status, wanted $want" >&2
		failures=$((failures + 1))
		return
	fi
	echo "ok: $what"
}
suite 77 "a suite skips a missing dependency outside strict mode"
suite 77 "a suite honours an explicit VIEWPORT_STRICT_TESTS=0 under CI" \
	CI=1 VIEWPORT_STRICT_TESTS=0
suite 77 "a suite honours an explicit VIEWPORT_STRICT_TESTS=false under CI" \
	CI=1 VIEWPORT_STRICT_TESTS=false
suite 1 "a suite fails a missing dependency under CI" CI=1

if [ "$failures" -ne 0 ]; then
	echo "FAIL: $failures runner verdict(s) wrong" >&2
	exit 1
fi
echo "all runner verdicts as documented"
