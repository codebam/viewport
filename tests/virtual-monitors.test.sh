#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# What scripts/virtual-monitors.sh refuses, and what a failed `up` puts back.
#
# Two things the script builds out of user input and kernel state can go wrong
# quietly. VIRTUAL_MONITORS_NAME becomes a path segment under
# /sys/kernel/config, and every operation below it is a root one, so a name with
# a slash or a `..` would point mkdir and rmdir outside the vkms directory —
# those cases run against a `run0` that only records what it was asked to do, so
# the assertion is that nothing privileged is reached at all.
#
# And `up` is a dozen root operations that only make sense together: a device
# directory with its planes, crtcs, encoders and connectors wired, a udev seat
# rule, a loaded module. A failure part-way used to leave the directory behind,
# and `up` then refused to start from it ("already exists; run 'down' first")
# about a device that was never finished. Those cases drive the real script in a
# user namespace with a tmpfs where configfs lives and shims for the commands
# that need a kernel, so they need no root, no vkms module and no real udev; the
# `preloaded` one checks the other half of the promise, that a module the
# machine already had is not unloaded by a rollback.
#
#   tests/virtual-monitors.test.sh
set -u

case "$0" in
*/*) here=${0%/*} ;;
*) here=. ;;
esac
root=$(cd "$here/.." && pwd)
. "$root/scripts/integration-run.sh"

# The prerequisites this script needs just to set up its harness. Under strict
# mode a missing one is a failure instead of a green run over nothing.
for tool in realpath mktemp mkdir cat chmod id unshare; do
	command -v "$tool" >/dev/null 2>&1 || skip_or_fail "no $tool on PATH"
done
script=$(realpath "$root/scripts/virtual-monitors.sh")
work=$(mktemp -d "$HOME/.virtual-monitors-test.XXXXXX")
trap 'rm -rf "$work"' EXIT

pass() { echo "ok: $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# A `run0` that records the privileged command and fails. Nothing below the
# checks in the script is meant to run in the name cases, so reaching this at
# all is what they are checking for.
mkdir -p "$work/bin"
cat >"$work/bin/run0" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >>"$AS_ROOT_LOG"
exit 1
STUB
chmod +x "$work/bin/run0"

# refused <name> — the script exits 2 with its usage message, and no root
# command was attempted, before anything has been created.
refused() {
	local name=$1 status
	: >"$work/as-root.log"
	env PATH="$work/bin:$PATH" AS_ROOT_LOG="$work/as-root.log" \
		VIRTUAL_MONITORS_NAME="$name" "$script" up >"$work/out" 2>&1
	status=$?
	[ "$status" -eq 2 ] ||
		fail "VIRTUAL_MONITORS_NAME='$name' exited $status, not 2: $(cat "$work/out")"
	grep -q "VIRTUAL_MONITORS_NAME" "$work/out" ||
		fail "the refusal of '$name' does not name the variable: $(cat "$work/out")"
	[ ! -s "$work/as-root.log" ] ||
		fail "VIRTUAL_MONITORS_NAME='$name' reached a root command first: $(cat "$work/as-root.log")"
	pass "VIRTUAL_MONITORS_NAME='$name' is refused before anything is created"
}

# `..` is the one that matters most: it passes the `test -d` guard in up()
# because the path it names is /sys/kernel/config, so a run that got past this
# would mkdir into configfs itself.
refused ..
refused ../elsewhere
refused bench/../other
refused "bench elsewhere"
refused 'bench;id'
refused 'bench*'

# The other half: a plain name is not refused. The stub then fails at the first
# root command, which is where this stops — the point is only that the name got
# past the check and into up().
if [ "$(id -u)" = 0 ]; then
	skip_or_fail "running as root, so the accepted-name cases would really load vkms"
else
	for name in bench vkms-1 a.b_c; do
		: >"$work/as-root.log"
		env PATH="$work/bin:$PATH" AS_ROOT_LOG="$work/as-root.log" \
			VIRTUAL_MONITORS_NAME="$name" "$script" up >"$work/out" 2>&1
		status=$?
		[ "$status" -ne 2 ] ||
			fail "VIRTUAL_MONITORS_NAME='$name' was refused: $(cat "$work/out")"
		grep -q "VIRTUAL_MONITORS_NAME" "$work/out" &&
			fail "VIRTUAL_MONITORS_NAME='$name' was refused: $(cat "$work/out")"
		grep -q "modprobe vkms" "$work/as-root.log" ||
			fail "VIRTUAL_MONITORS_NAME='$name' did not reach up()'s first step: $(cat "$work/as-root.log")"
		pass "VIRTUAL_MONITORS_NAME='$name' is accepted"
	done
fi

# ---------------------------------------------------------------------------
# up()'s rollback, in a user namespace.
#
# uid 0 inside, a tmpfs where configfs is mounted, and a bind mount over
# /run/udev so the seat rule lands somewhere writable. Everything that needs a
# kernel is shimmed: the module is not really loaded and the card never
# appears, which is all the script's steps need to be exercised.
# ---------------------------------------------------------------------------
if [ ! -d /run/udev ]; then
	skip_or_fail "/run/udev does not exist, so the seat rule cannot be redirected"
fi
# The probe is the two mounts the cases themselves need, so a machine that can
# start a namespace but not mount over configfs (an Ubuntu 24.04 runner with
# unprivileged namespaces restricted, say) skips instead of failing — and
# under strict mode that skip is a failure, not a green pass over the rollback
# cases that never ran.
if ! unshare -mr -- bash -c 'mount -t tmpfs none /sys/kernel/config &&
	mount --bind /run/udev /run/udev' >/dev/null 2>&1; then
	skip_or_fail "no user namespace here can mount over configfs and /run/udev, so the rollback cases cannot run"
fi

ns=$work/ns.sh
cat >"$ns" <<'INNER'
#!/usr/bin/env bash
set -u
script=$1 dir=$2 mode=$3
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$dir/bin" "$dir/udev"
mount -t tmpfs none /sys/kernel/config ||
	fail "could not put a tmpfs over /sys/kernel/config"
mount --bind "$dir/udev" /run/udev ||
	fail "could not bind a directory over /run/udev"
[ "$(id -u)" = 0 ] || fail "the namespace did not give uid 0"

if [ "$mode" = preloaded ]; then
	# vkms as the machine would have found it, so a rollback must leave it be.
	mount -t tmpfs none /sys/module || fail "could not put a tmpfs over /sys/module"
	mkdir -p /sys/module/vkms
fi

# A tmpfs is not configfs, so these shims are the parts of configfs the script
# leans on: a group grows its default sub-groups with it, a group takes them
# away when it is removed (only when empty, as configfs insists), and an
# attribute is not a directory entry. Each shim is the real command for every
# path it does not model, so rm, ln, the plane and connector directories and the
# seat rule are all genuine.
REAL_MKDIR=$(command -v mkdir)
REAL_RMDIR=$(command -v rmdir)
REAL_CP=$(command -v cp)
export REAL_MKDIR REAL_RMDIR REAL_CP
cat >"$dir/bin/mkdir" <<'STUB'
#!/bin/sh
# planes/, crtcs/, encoders/, connectors/ come with the device; a plane and an
# encoder have possible_crtcs/, a connector possible_encoders/.
dev=/sys/kernel/config/vkms
for arg in "$@"; do
	case $arg in
	"$dev"/*/planes/* | "$dev"/*/encoders/*) groups=possible_crtcs ;;
	"$dev"/*/connectors/*) groups=possible_encoders ;;
	"$dev"/*/*) groups= ;;
	"$dev"/*) groups="planes crtcs encoders connectors" ;;
	*) continue ;;
	esac
	"$REAL_MKDIR" -p "$arg" || exit 1
	for g in $groups; do
		"$REAL_MKDIR" -p "$arg/$g" || exit 1
	done
	exit 0
done
exec "$REAL_MKDIR" "$@"
STUB
cat >"$dir/bin/rmdir" <<'STUB'
#!/bin/sh
# The defaults go with the group, but only if they are empty: a device with a
# connector still in it has to refuse to be removed, which is what keeps the
# leftover check in the test honest.
dev=/sys/kernel/config/vkms
for arg in "$@"; do
	case $arg in
	"$dev"/*/planes/* | "$dev"/*/encoders/*) groups=possible_crtcs ;;
	"$dev"/*/connectors/*) groups=possible_encoders ;;
	"$dev"/*/*) groups= ;;
	"$dev"/*) groups="planes crtcs encoders connectors" ;;
	*) continue ;;
	esac
	for g in $groups; do
		"$REAL_RMDIR" "$arg/$g" 2>/dev/null
	done
	exec "$REAL_RMDIR" "$@"
done
exec "$REAL_RMDIR" "$@"
STUB
cat >"$dir/bin/cp" <<'STUB'
#!/bin/sh
# A configfs attribute is written by copying a value onto it. In a tmpfs that
# would leave a file where the kernel has none, and the file would then be an
# entry blocking the rmdir that removes the group. Record the value instead.
case ${2:-} in
/sys/kernel/config/vkms/*)
	echo "write $2 $(cat "$1")" >>"$CALLS"
	exit 0
	;;
esac
exec "$REAL_CP" "$@"
STUB
cat >"$dir/bin/modprobe" <<'STUB'
#!/bin/sh
echo "modprobe $*" >>"$CALLS"
# What loading the module does in the kernel: configfs grows a vkms/ directory,
# which is also how the script tests for configfs support. Only the load is
# imitated; the unload is recorded and nothing else, so that whatever disappears
# after a failure was removed by the rollback and not by the unload.
case "$*" in
vkms) "$REAL_MKDIR" -p /sys/kernel/config/vkms ;;
esac
exit 0
STUB
# The real sleep is two seconds per up(), and the test has no reason to wait.
cat >"$dir/bin/sleep" <<'STUB'
#!/bin/sh
exit 0
STUB
cat >"$dir/bin/udevadm" <<'STUB'
#!/bin/sh
echo "udevadm $*" >>"$CALLS"
case "$*" in
"control --reload")
	# What up() has made at this point, recorded before the failure so the test
	# can tell the rollback ran against a real half-built state and not an
	# empty one.
	printf 'rule=%s device=%s\n' \
		"$(test -e /run/udev/rules.d/99-vkms-seat.rules && echo present || echo absent)" \
		"$(test -d /sys/kernel/config/vkms/bench && echo present || echo absent)" \
		>>"$SNAPSHOT"
	[ -n "${FAIL_RELOAD:-}" ] && exit 1
	;;
esac
exit 0
STUB
chmod +x "$dir/bin/mkdir" "$dir/bin/rmdir" "$dir/bin/cp" \
	"$dir/bin/modprobe" "$dir/bin/sleep" "$dir/bin/udevadm"
export PATH="$dir/bin:$PATH" CALLS="$dir/calls" SNAPSHOT="$dir/snapshot"
: >"$CALLS"
: >"$SNAPSHOT"

device=/sys/kernel/config/vkms/bench
rule=/run/udev/rules.d/99-vkms-seat.rules

case $mode in
rollback | preloaded)
	FAIL_RELOAD=1 "$script" up 2 >"$dir/out" 2>&1
	status=$?
	[ "$status" -ne 0 ] || fail "up exited 0 with the udev reload failing"
	grep -q '^rule=present device=present$' "$SNAPSHOT" ||
		fail "up did not fail with the rule and the device both in place: $(cat "$SNAPSHOT")"
	[ ! -e "$device" ] ||
		fail "a failed up left the device directory behind: $(find "$device" 2>/dev/null | head -3)"
	[ ! -e "$rule" ] || fail "a failed up left the seat rule behind"
	grep -q "failed part-way" "$dir/out" ||
		fail "a failed up does not say it is rolling back: $(cat "$dir/out")"
	grep -q '^modprobe vkms$' "$CALLS" || fail "up never loaded the module"
	if [ "$mode" = preloaded ]; then
		grep -q '^modprobe -r vkms$' "$CALLS" &&
			fail "a rollback unloaded a module that was already loaded"
		echo "ok: a failed up leaves a module it did not load alone"
	else
		grep -q '^modprobe -r vkms$' "$CALLS" ||
			fail "a rollback did not unload the module up loaded"
		grep -q "^write $device/enabled 0$" "$CALLS" ||
			fail "a rollback did not disable the device before removing it"
	fi
	;;
happy)
	"$script" up 2 >"$dir/out" 2>&1 || fail "up 2 failed: $(cat "$dir/out")"
	# The wiring a real card has: symlinked possible_crtcs and a primary plane.
	[ -L "$device/planes/plane1/possible_crtcs/crtc1" ] ||
		fail "plane1 is not wired to crtc1"
	[ -L "$device/connectors/connector1/possible_encoders/encoder1" ] ||
		fail "connector1 is not wired to encoder1"
	grep -q "^write $device/planes/plane1/type 1$" "$CALLS" ||
		fail "plane1 is not a primary plane"
	grep -q "^write $device/enabled 1$" "$CALLS" ||
		fail "up did not enable the device"
	[ -e "$device/connectors/connector1" ] || fail "up 2 did not make a second connector"
	[ -e "$rule" ] || fail "up did not install the seat rule"
	# The rollback is armed only while up() runs; a successful one must not undo
	# itself on the way out, and down() still has to remove all of it.
	"$script" down >"$dir/out" 2>&1 || fail "down failed after a good up: $(cat "$dir/out")"
	[ ! -e "$device" ] || fail "down left the device directory behind"
	[ ! -e "$rule" ] || fail "down left the seat rule behind"
	echo "ok: up 2 configures the device and down removes it"
	;;
*) fail "unknown mode $mode" ;;
esac
INNER
chmod +x "$ns"

# `rollback` also stands in for the retry the leftover directory used to block:
# if up() had left the device behind, the next case could not create it and the
# "already exists" exit would fail the test.
for mode in rollback preloaded happy; do
	unshare -mr -- bash "$ns" "$script" "$work/ns-$mode" "$mode" ||
		fail "the $mode case failed"
done
pass "a failed up rolls back, and a good one still configures two screens"

echo "all virtual-monitors refusals hold"
