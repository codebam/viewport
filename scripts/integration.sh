#!/usr/bin/env bash
# Run the Wayland integration tests against a compositor binary.
#
#   cargo build --bin viewport
#   scripts/integration.sh target/debug/viewport
#   scripts/integration.sh result/bin/viewport
#
# The debug build matters to three of them. output-order, output-revert and
# workspace drive the control socket from python3, which the compositor only
# classifies as trusted through VIEWPORT_IPC_TRUST_EXE — a debug-build-only
# variable (docs/ipc.md § Control-socket trust). A release binary refuses it,
# so those three skip (77) against one and say they need a debug build; they
# are not, and cannot be, exercised against `result/bin/viewport`. Under CI a
# skip is a failure (see strict_tests), which is why the CI job builds and
# drives `target/debug/viewport` rather than the packaged release binary:
#
#   cargo build --bin viewport --bin viewport-shell-gtk
#   scripts/integration.sh target/debug/viewport
#
# These are the tests that define parity between the two compositors — see
# "Parity, and when the C tree goes" in docs/RUST-REWRITE.md. They take the
# binary as an argument and do not care which language wrote it: they start it
# headless, drive it with real clients over a real socket, and look at what
# comes back.
#
# These used to be meson targets, which is why this script compiles the clients
# by hand: meson.build declared wlroots and wpe-webkit at the top level, so
# `meson setup` failed on a machine that had neither, even for targets that
# used neither. meson is gone with the C compositor and the reasoning outlived
# it — the clients link wayland-client and the generated marshalling code and
# nothing else, which is what keeps this suite on a runner with no compositor
# dependencies at all.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
VIEWPORT=${1:-$root/build/artery}
if [ ! -x "$VIEWPORT" ]; then
	echo "not an executable: $VIEWPORT" >&2
	exit 2
fi
VIEWPORT=$(realpath "$VIEWPORT")
export PATH="$root/build:$PATH"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

protocols=$(pkg-config --variable=pkgdatadir wayland-protocols)

# The same list meson.build builds these clients from. Client side, so both
# halves: the header to compile against and the marshalling code to link.
generate() {
	local name=$1 xml=$2
	wayland-scanner client-header "$xml" "$work/$name-client-protocol.h"
	wayland-scanner private-code "$xml" "$work/$name-protocol.c"
	echo "$work/$name-protocol.c"
}

sources=()
sources+=("$(generate xdg-shell "$protocols/stable/xdg-shell/xdg-shell.xml")")
sources+=("$(generate ext-foreign-toplevel-list-v1 \
	"$protocols/staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1.xml")")
sources+=("$(generate ext-image-capture-source-v1 \
	"$protocols/staging/ext-image-capture-source/ext-image-capture-source-v1.xml")")
sources+=("$(generate ext-image-copy-capture-v1 \
	"$protocols/staging/ext-image-copy-capture/ext-image-copy-capture-v1.xml")")
sources+=("$(generate ext-session-lock-v1 \
	"$protocols/staging/ext-session-lock/ext-session-lock-v1.xml")")
sources+=("$(generate ext-background-effect-v1 \
	"$protocols/staging/ext-background-effect/ext-background-effect-v1.xml")")
# Vendored, as on the server side: the frame probe has to stay visible on a
# chosen output even while a game is fullscreen on another.
sources+=("$(generate wlr-layer-shell-unstable-v1 \
	"$root/protocols/wlr-layer-shell-unstable-v1.xml")")
# The two wlr protocols the server dispatch is hand-written for, vendored here
# at the version the server binds; and the staging workspace protocol, which
# like the other staging protocols comes from wayland-protocols.
sources+=("$(generate wlr-foreign-toplevel-management-unstable-v1 \
	"$root/protocols/wlr-foreign-toplevel-management-unstable-v1.xml")")
sources+=("$(generate wlr-output-management-unstable-v1 \
	"$root/protocols/wlr-output-management-unstable-v1.xml")")
sources+=("$(generate ext-workspace-v1 \
	"$protocols/staging/ext-workspace/ext-workspace-v1.xml")")
sources+=("$(generate color-representation-v1 \
	"$protocols/staging/color-representation/color-representation-v1.xml")")
# The colour management protocol, which is what a game's HDR mode actually
# depends on: Wine reads the two Windows descriptions here as the answer to
# whether the display can do HDR at all.
sources+=("$(generate color-management-v1 \
	"$protocols/staging/color-management/color-management-v1.xml")")
# Vendored for the same reason wlr-layer-shell is: the virtual keyboard
# protocol lives in wayland-protocols-misc now (where Smithay's server side
# gets it from), not in the wayland-protocols package this script reads, so
# there is no installed copy to generate from on a current system.
sources+=("$(generate virtual-keyboard-unstable-v1 \
	"$root/protocols/virtual-keyboard-unstable-v1.xml")")

for client in paint capture lock foreign-toplevel output-management workspace background-effect \
	color-representation color-management virtual-keyboard; do
	# shellcheck disable=SC2046 # pkg-config output is a word list on purpose
	cc -std=c11 -Wall -Wextra -Wno-unused-parameter \
		-I"$work" \
		-o "$work/$client-client" \
		"$root/tests/$client-client.c" "${sources[@]}" \
		$(pkg-config --cflags --libs wayland-client) -lm
done

# The spec's 0700 directory. Without it these fall back to a world-writable
# /tmp shared with every other process on the machine, socket and lock file
# included.
if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
	XDG_RUNTIME_DIR="$work/runtime"
	mkdir -p "$XDG_RUNTIME_DIR"
	chmod 700 "$XDG_RUNTIME_DIR"
	export XDG_RUNTIME_DIR
fi

failed=0
# The strict-mode policy and the verdict each exit status gets. Sourced so
# tests/integration-runner.test.sh exercises the real policy without a
# compositor, and so the rule that only window-rule-blur may skip under
# VIEWPORT_RULE_TEST_SKIP_SHELL has one owner.
. "$root/scripts/integration-run.sh"

# CI is not a workstation shell: `foot`, which the view.configured clamp in
# view-ipc.test.sh needs, is in `workstationShell` while the CI job runs under
# `nix develop .#rust`. A test that skips for a missing dependency therefore
# reports a green build over a check nothing automated performs, so under CI a
# missing dependency is a failure. The tests read `CI` themselves; exporting
# the policy here keeps it in one place for every suite this script runs.
#
# Only when nothing was named: an explicit VIEWPORT_STRICT_TESTS wins,
# including the 0/false opt-out. Force-setting it here overwrote exactly the
# documented way out for a run that cannot have the package.
if [ -z "${VIEWPORT_STRICT_TESTS:-}" ]; then
	case "${CI:-}" in
	""|0|false) ;;
	*) export VIEWPORT_STRICT_TESTS=1 ;;
	esac
fi

# Every test, then the verdict — a run that stops at the first failure tells
# you less than one that says which of them are broken.
#
# The harness's own policy first, both cheap and neither needing Wayland: the
# verdict each exit status gets (and the one skip the shell opt-out excuses),
# then the trust-dependent suites' skip path against a stub that starts up
# like a release build.
run integration-runner "$root/tests/integration-runner.test.sh"
run ipc-trust-release "$root/tests/ipc-trust-release.test.sh"
# The name in VIRTUAL_MONITORS_NAME is a root-owned path under configfs, and a
# failed `up` has to put back what it had made. Neither needs a compositor.
run virtual-monitors "$root/tests/virtual-monitors.test.sh"
# What the stall capture refuses: a control socket, a gdb or an output path it
# will not take, and the unit's own message when it cannot attach. Needs no
# compositor, root or systemd.
run stall-watch "$root/tests/stall-watch.test.sh"
# Zero-Rust policy: no *.rs, Cargo.toml, or Cargo.lock files remain in the repo.
run zero-rust-policy "$root/tests/zero-rust-policy.test.sh"

run capture-tiling "$root/tests/capture.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/capture-client" tiling
run capture-scrolling "$root/tests/capture.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/capture-client" scrolling
run capture-private "$root/tests/capture.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/capture-client" tiling private
run capture-private-scrolling "$root/tests/capture.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/capture-client" scrolling private
run capture-popup-effect "$root/tests/capture.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/capture-client" tiling public popup
run see-through "$root/tests/see-through.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/capture-client"
run background-effect "$root/tests/background-effect.test.sh" \
	"$VIEWPORT" "$work/background-effect-client" "$work/capture-client"
run window-rule-blur "$root/tests/window-rule-blur.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/capture-client"
run color-representation "$root/tests/color-representation.test.sh" \
	"$VIEWPORT" "$work/color-representation-client"
run color-management "$root/tests/color-management.test.sh" \
	"$VIEWPORT" "$work/color-management-client"
run output-order "$root/tests/output-order.test.sh" "$VIEWPORT"
run output-revert "$root/tests/output-revert.test.sh" "$VIEWPORT"

# The screencast frontend is Rust — it speaks D-Bus rather than Wayland, so it
# is a cargo example beside the compositor's own crate rather than one more
# client compiled by hand up there. Skipped rather than failed where there is
# no toolchain: this suite also runs against a binary built by nix on a machine
# that has no cargo at all. A build that runs and fails is different, and is
# reported as a failure rather than falling through to the skip — swallowing
# it with `|| true` turned a broken example into a green run over a suite
# that never ran, which is the same hole strict mode exists to close. The
# verdict for that case is strict_skip, in scripts/integration-run.sh.

# Build a cargo example the suites below drive. Returns non-zero (and records
# the failure under the suite's name) when cargo ran and the build failed, so
# the caller can skip the suite without hiding why; a machine with no cargo
# at all is not an error, it is the documented skip case strict_skip owns.
# The example binary keeps its usual path either way.
#
# That path is where cargo was told to build, which is not necessarily
# $root/target: an explicit CARGO_TARGET_DIR overrides the per-checkout default
# (docs/worktrees.md). Looking in $root/target regardless reported "no
# portal-frontend" for a toolchain that had just built one elsewhere, and every
# D-Bus example suite then skipped — a failure under CI for a dependency that
# was present.
target_dir=${CARGO_TARGET_DIR:-$root/target}
# A relative CARGO_TARGET_DIR is resolved by cargo against the directory it is
# run from, and the build below runs in $root; resolve it the same way here so
# the check reads where the build actually wrote rather than against whatever
# directory this script happened to be started in.
case "$target_dir" in
/*) ;;
*) target_dir="$root/$target_dir" ;;
esac
build_example() {
	local name=$1 example=$2
	local dest=$3
	[ -x "$dest" ] && return 0
	[ -x "$root/build/$example" ] && return 0
	command -v blood >/dev/null || return 0
	mkdir -p "$root/build"
	if [ ! -x "$root/build/artery-test-helpers" ]; then
		if ! (cd "$root" && blood build artery.test_helpers.main -o "$root/build/artery-test-helpers"); then
			echo "=== $name: FAIL (blood build artery.test_helpers.main failed)" >&2
			failed=1
			return 1
		fi
	fi
	cat > "$root/build/$example" <<EOF
#!/bin/sh
exec "\$(dirname "\$0")/artery-test-helpers" --helper $example "\$@"
EOF
	chmod 755 "$root/build/$example"
}

resolve_helper() {
	local example=$1 fallback=$2
	if [ -x "$root/build/$example" ]; then
		echo "$root/build/$example"
	else
		echo "$fallback"
	fi
}

frontend=$(resolve_helper portal-frontend "$target_dir/debug/examples/portal-frontend")
build_example screencast-restore portal-frontend "$frontend" || true
frontend=$(resolve_helper portal-frontend "$frontend")
if [ -x "$frontend" ]; then
	run screencast-restore "$root/tests/screencast-restore.test.sh" \
		"$VIEWPORT" "$frontend" "$work/paint-client"
else
	strict_skip screencast-restore "no portal-frontend to run it with"
fi
tray_item=$(resolve_helper tray-item "$target_dir/debug/examples/tray-item")
build_example tray tray-item "$tray_item" || true
tray_item=$(resolve_helper tray-item "$tray_item")
if [ -x "$tray_item" ]; then
	run tray "$root/tests/tray.test.sh" "$VIEWPORT" "$tray_item"
else
	strict_skip tray "no tray-item to run it with"
fi

mpris_player=$(resolve_helper mpris-player "$target_dir/debug/examples/mpris-player")
build_example mpris mpris-player "$mpris_player" || true
mpris_player=$(resolve_helper mpris-player "$mpris_player")
if [ -x "$mpris_player" ]; then
	run mpris "$root/tests/mpris.test.sh" "$VIEWPORT" "$mpris_player"
else
	strict_skip mpris "no mpris-player to run it with"
fi

# Needs dbus-monitor and a private bus, and skips (77) without either.
run appearance "$root/tests/appearance.test.sh" "$VIEWPORT"

# Needs gdbus and a private bus, and skips (77) without either. The holder is a
# cargo example for the reason the frontend and the tray item are: it speaks
# D-Bus rather than Wayland. Without it only the interface checks could run and
# the two deadline checks — which need a connection that stays open — would be
# skipped, so this is gated like the other example-backed suites rather than
# handed an absent path and left to skip half its contract.
inhibit_holder=$(resolve_helper inhibit-holder "$target_dir/debug/examples/inhibit-holder")
build_example inhibit inhibit-holder "$inhibit_holder" || true
inhibit_holder=$(resolve_helper inhibit-holder "$inhibit_holder")
if [ -x "$inhibit_holder" ]; then
	run inhibit "$root/tests/inhibit.test.sh" "$VIEWPORT" "$inhibit_holder"
else
	strict_skip inhibit "no inhibit-holder to run it with"
fi

# Needs wl-copy and wl-paste, and skips (77) without them.
run clipboard "$root/tests/clipboard.test.sh" "$VIEWPORT"

# The order the compositor tears itself down in, with a python stub standing in
# for the shell process. Skips (77) without python3.
run shell-stop "$root/tests/shell-stop.test.sh" "$VIEWPORT"

# The shell.reload wire event, driven the only way a headless test can reach
# it: an atomic save of a --watch-shell page, with a python stub attached
# through VIEWPORT_SHELL_BIN so shell_clients is not empty. Skips (77) without
# python3.
run shell-reload "$root/tests/shell-reload.test.sh" "$VIEWPORT"

# The shell-pacing contract between the compositor's log line and
# scripts/bench-shell.py: no compositor, no session, just the parse — a
# marker or field rename on either side fails here rather than silently
# emptying the pacing columns of the next bench run. Skips (77) without
# python3.
run bench-shell-parse "$root/tests/bench-shell-parse.test.sh"

# What is kept after a popup has gone: the notification on the bus, and the
# history read back the way the shell's centre reads it. The helper makes two
# Notify calls on one connection so the second is allowed to replace the first;
# two gdbus processes intentionally have different notification ownership.
notification_sender=$(resolve_helper notification-sender "$target_dir/debug/examples/notification-sender")
build_example notification-centre notification-sender "$notification_sender" || true
notification_sender=$(resolve_helper notification-sender "$notification_sender")
if [ -x "$notification_sender" ]; then
	run notification-centre "$root/tests/notification-centre.test.sh" \
		"$VIEWPORT" "$notification_sender"
else
	strict_skip notification-centre "no notification-sender to run it with"
fi

run session-lock-crash "$root/tests/lock.test.sh" \
	"$VIEWPORT" "$work/lock-client" "$work/capture-client" "$work/paint-client"
run session-lock-takeover "$root/tests/lock-takeover.test.sh" \
	"$VIEWPORT" "$work/lock-client"
run session-lock-lifecycle "$root/tests/lock-lifecycle.test.sh" \
	"$VIEWPORT" "$work/lock-client"
# The other lock screen: the one this compositor draws itself, and what it does
# when nothing can draw it. No lock client, because there is no second process
# in that story at all.
run session-lock-builtin "$root/tests/lock-builtin.test.sh" \
	"$VIEWPORT" "$work/capture-client" "$work/paint-client"
run session-lock-delay "$root/tests/lock-delay.test.sh" \
	"$VIEWPORT" "$work/capture-client" "$work/paint-client" \
	"$work/virtual-keyboard-client"
# Hostile virtual-keyboard keymaps must be refused without faulting the
# compositor or dropping an accepted keymap (FIXES #96).
run virtual-keyboard-keymap "$root/tests/virtual-keyboard-keymap.test.sh" \
	"$VIEWPORT" "$work/virtual-keyboard-client"
run foreign-toplevel "$root/tests/foreign-toplevel.test.sh" \
	"$VIEWPORT" "$work/foreign-toplevel-client" "$work/paint-client"
run output-management "$root/tests/output-management.test.sh" \
	"$VIEWPORT" "$work/output-management-client"
run workspace "$root/tests/workspace.test.sh" \
	"$VIEWPORT" "$work/workspace-client"

# Compiles its own client, because these are the tests here that need X11 and
# the suite is deliberately buildable without it. Skips where there is none.
run xwayland-focus "$root/tests/xwayland-focus.test.sh" "$VIEWPORT"
run xwayland-scale "$root/tests/xwayland-scale.test.sh" "$VIEWPORT"
run xwayland-float "$root/tests/xwayland-float.test.sh" "$VIEWPORT"
run xwayland-clipboard "$root/tests/xwayland-clipboard.test.sh" "$VIEWPORT"
run xwayland-fullscreen "$root/tests/xwayland-fullscreen.test.sh" \
	"$VIEWPORT" "$work/foreign-toplevel-client"
run xwayland-warp-hint "$root/tests/xwayland-warp-hint.test.sh" "$VIEWPORT"
# An X11 title change reaches the shell, and a keyboard grab is only the
# focused window's.
run xwayland-props "$root/tests/xwayland-props.test.sh" "$VIEWPORT"
run xwayland-grab "$root/tests/xwayland-grab.test.sh" "$VIEWPORT"
# The other half of the same dance: a capture that is still held while the
# shell changes what it draws. Pressing Mod4 must not reach the game as aim.
run xwayland-capture-overlay "$root/tests/xwayland-capture-overlay.test.sh" "$VIEWPORT"
run xwayland-xtest-portal "$root/tests/xwayland-xtest-portal.test.sh" "$VIEWPORT"

# Control-socket IPC gaps: messages with no headless test that sends them via
# `viewport msg` and asserts the answer plus the state change. See
# docs/ipc-coverage.md for the message -> test table.
run view-ipc "$root/tests/view-ipc.test.sh" \
	"$VIEWPORT" "$work/paint-client" "$work/foreign-toplevel-client"
run shell-session-ipc "$root/tests/shell-session-ipc.test.sh" \
	"$VIEWPORT" "$work/paint-client"
run config-output-ipc "$root/tests/config-output-ipc.test.sh" \
	"$VIEWPORT"
if [ -x "$notification_sender" ]; then
	run services-ipc "$root/tests/services-ipc.test.sh" "$VIEWPORT" "$notification_sender"
else
	strict_skip services-ipc "no notification-sender to run it with"
fi

exit "$failed"
