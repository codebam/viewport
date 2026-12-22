# SPDX-License-Identifier: MIT
#
# How scripts/integration.sh reads a suite's exit status: the strict-mode
# policy, the verdict each status gets, and the one skip the shell opt-out is
# allowed to excuse.
#
# Sourced by scripts/integration.sh and by tests/integration-runner.test.sh,
# so the policy has one owner and is tested without a compositor, a client
# build or a suite tree.
#
# Expects, in the caller's scope:
#   failed — 0 or 1; set to 1 by a failing suite, and the script's exit status.

# `foot`, which the view.configured clamp in view-ipc.test.sh needs, is in
# `workstationShell` while CI runs under `nix develop .#rust`. A test that
# skips for a missing dependency therefore reports a green build over a check
# nothing automated performs, so CI makes a missing dependency a failure.
#
# An explicit VIEWPORT_STRICT_TESTS wins over CI in both directions: 1 is
# strict, and 0/false is the deliberate opt-out for a run that really cannot
# have the package. Treating CI as an unbeatable second opinion — which is
# what this did — meant the documented opt-out never took effect under CI at
# all.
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

# Run one suite and read its status into the verdict. Every suite is bounded:
# a hung compositor or client must fail as this suite (GNU timeout exits 124,
# which reads as FAIL below) with its name attached, not burn the job-level
# timeout-minutes unattributed. Override with VIEWPORT_TEST_TIMEOUT, a GNU
# timeout duration (120s, 5m, ...). No timeout binary, no wrapping — the suite
# still runs.
run() {
	local name=$1
	shift
	echo "=== $name"
	local status=0
	if command -v timeout >/dev/null 2>&1; then
		timeout -k 10s "${VIEWPORT_TEST_TIMEOUT:-120s}" "$@" || status=$?
	else
		"$@" || status=$?
	fi
	# 77 is the automake convention a test uses to say it could not run at
	# all. Outside strict mode that is a skip; under VIEWPORT_STRICT_TESTS
	# or CI it is a failure — a green run over suites that never ran is the
	# thing strict mode exists to prevent.
	#
	# The one exemption is a deliberate opt-out already in effect,
	# VIEWPORT_RULE_TEST_SKIP_SHELL: window-rule-blur skips under it because
	# a hosted runner cannot run the real shell at all, which is a known
	# environment limit rather than a missing package this shell could
	# simply install. It is named by suite, not by flag alone — exempting
	# every exit-77 while the flag is set let any other suite's missing
	# dependency pass as a skip, which is the hole strict mode closes.
	if [ "$status" -eq 0 ]; then
		echo "=== $name: pass"
	elif [ "$status" -eq 77 ]; then
		local exempt=0
		if [ "$name" = "window-rule-blur" ] && [ -n "${VIEWPORT_RULE_TEST_SKIP_SHELL:-}" ]; then
			exempt=1
		fi
		if strict_tests && [ "$exempt" -eq 0 ]; then
			echo "=== $name: FAIL (skipped under VIEWPORT_STRICT_TESTS/CI — a dependency this run required was missing)" >&2
			failed=1
		else
			echo "=== $name: skipped"
		fi
	else
		echo "=== $name: FAIL" >&2
		failed=1
	fi
}

# The verdict for a suite this script could not even start — a cargo example
# that is not built and cannot be built here. Same strictness as an exit-77
# suite, and for the same reason: a build that never ran is not a pass.
strict_skip() {
	local name=$1 reason=$2
	if strict_tests; then
		echo "=== $name: FAIL ($reason under VIEWPORT_STRICT_TESTS/CI)" >&2
		failed=1
	else
		echo "=== $name: skipped, $reason"
	fi
}

# A suite's own exit when a prerequisite is missing: under strict mode that is
# a failure (1), otherwise the automake skip (77) run() above already knows
# how to read. Shared here so the standalone shell suites that run outside
# integration.sh's wrapper use the same policy instead of echoing "skip" and
# exiting 0, which looked like a pass to every caller.
skip_or_fail() {
	if strict_tests; then
		echo "FAIL: $1" >&2
		exit 1
	fi
	echo "SKIP: $1" >&2
	exit 77
}
