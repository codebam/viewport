#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# The embedded Servo compile policy (F7): the crate stays outside the root
# workspace, CI never compiles it, and the manual compile-check command is
# recorded in the crate notes, the backend guide, CI and the retired roadmap
# entry. The manifest and lock still have to resolve without an engine build.
#
# This is a policy drift test, not a compile test: compiling the crate would
# build the pinned `servo` engine from source. It needs no compositor, no
# Servo build and no network — only bash, python3 and `cargo metadata`.
#
#   tests/servo-compile-policy.test.sh
set -u

case "$0" in
*/*) here=${0%/*} ;;
*) here=. ;;
esac
root=$(cd "$here/.." && pwd)
. "$root/scripts/integration-run.sh"
manifest="$root/crates/viewport-shell-servo/Cargo.toml"
agents="$root/crates/viewport-shell-servo/AGENTS.md"
docs="$root/docs/shell-backends.md"
ci="$root/.github/workflows/ci.yml"
roadmap="$root/docs/roadmap.md"
history="$root/docs/roadmap-history.md"
command="nix develop --command bash -euo pipefail -c 'cd crates/viewport-shell-servo && cargo check --locked --all-targets'"

pass() { echo "ok: $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

command -v python3 >/dev/null 2>&1 ||
	skip_or_fail "python3 is required to parse Cargo.toml"

# Root workspace: the crate is explicitly excluded and not a member.
python3 - "$root/Cargo.toml" <<'PY' || fail "crates/viewport-shell-servo is not excluded by the root workspace"
import sys, tomllib

with open(sys.argv[1], "rb") as fh:
    root = tomllib.load(fh)
workspace = root.get("workspace", {})
member = "crates/viewport-shell-servo"
if member in workspace.get("members", []):
    raise SystemExit(f"{member} is a root workspace member")
if member not in workspace.get("exclude", []):
    raise SystemExit(f"{member} is missing from workspace.exclude")
PY
pass "viewport-shell-servo is excluded from the root workspace"

# Its own workspace root and lockfile are what make that exclusion buildable.
[ -f "$root/crates/viewport-shell-servo/Cargo.lock" ] ||
	fail "crates/viewport-shell-servo/Cargo.lock is missing"
grep -Eq '^\[workspace\][[:space:]]*$' "$manifest" ||
	fail "crates/viewport-shell-servo/Cargo.toml has no [workspace] table"
pass "viewport-shell-servo carries its own [workspace] and Cargo.lock"

# The manual command must be stated in every place an operator or reviewer
# looks, and F7 must not be left as an open roadmap item.
for file in "$agents" "$docs" "$ci" "$history"; do
	grep -Fq "$command" "$file" ||
		fail "${file#"$root"/} does not state the manual compile-check command"
done
grep -Fq '`F7` — Servo compile policy' "$roadmap" &&
	fail "docs/roadmap.md still lists F7 as an open item"
pass "the manual compile-check command is recorded and F7 is retired"

# CI must not quietly start compiling the engine-bearing crate. `cargo deny`
# against its manifest is expected and allowed; check/build/test/clippy is not.
if grep -Eq 'cargo (check|build|test|clippy).*crates/viewport-shell-servo' "$ci"; then
	fail ".github/workflows/ci.yml now compiles the excluded Servo crate"
fi
grep -Fq 'tests/servo-compile-policy.test.sh' "$ci" ||
	fail ".github/workflows/ci.yml does not name this policy guard"
pass "CI keeps the Servo crate out of automatic compilation"

# The manifest and lock resolve without fetching or compiling Servo.
if command -v cargo >/dev/null 2>&1; then
	if out=$(cargo metadata --manifest-path "$manifest" --locked --no-deps --format-version 1 2>&1 >/dev/null); then
		pass "excluded Servo manifest and lock resolve without an engine build"
	else
		fail "cargo metadata --locked --no-deps failed: $out"
	fi
else
	skip_or_fail "cargo not on PATH; manifest metadata check not run"
fi

echo "PASS: servo compile policy"
