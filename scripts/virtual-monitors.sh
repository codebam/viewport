#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Virtual monitors, for testing multi-output behaviour without monitors.
#
#   ./scripts/virtual-monitors.sh up          # two virtual screens
#   ./scripts/virtual-monitors.sh up 3        # three
#   ./scripts/virtual-monitors.sh status      # what exists now
#   ./scripts/virtual-monitors.sh unplug 0    # hotplug: pull the first one out
#   ./scripts/virtual-monitors.sh plug 0      # and put it back
#   ./scripts/virtual-monitors.sh down        # remove everything this made
#
# Why this exists: most of what goes wrong in this compositor goes wrong on the
# second output or the second GPU, and neither is reachable from the test
# suite. `control_socket.rs` churns hotplug against the *headless* backend,
# which has its own output code — so a DRM-only fault reads as a passing test.
# Ten bugs were found in one afternoon by running the real compositor against
# the screens this makes, including a monitor that was never released when
# unplugged and an active output that went on naming a screen that had gone.
#
# It needs root, and takes it through run0 or sudo. Everything it creates lives
# in memory: nothing here survives a reboot, and `down` undoes all of it.
set -euo pipefail

# ---------------------------------------------------------------------------
# Root, and how to get it.
#
# NixOS has neither sudo nor doas by default and does have run0, so both are
# tried rather than one being assumed.
# ---------------------------------------------------------------------------
if [ "$(id -u)" = 0 ]; then
    as_root() { "$@"; }
elif command -v run0 >/dev/null 2>&1; then
    as_root() { run0 --no-ask-password "$@"; }
elif command -v sudo >/dev/null 2>&1; then
    as_root() { sudo "$@"; }
else
    echo "no run0 and no sudo: this needs root to load vkms and write configfs." >&2
    exit 1
fi

DEVICE=${VIRTUAL_MONITORS_NAME:-bench}
# The name is one path segment under configfs, and every operation below builds
# a root-owned path out of it. A slash or a `..` would move that path out of the
# vkms directory — `up` would mkdir and `down` would rmdir wherever it pointed —
# and `..` even passes the `test -d` guard in up() before anything is created.
# Letters, digits, dot, underscore and hyphen are enough for a name and cannot
# leave the directory.
case $DEVICE in
    . | .. | *[!A-Za-z0-9._-]*)
        echo "VIRTUAL_MONITORS_NAME has to be a plain name of letters, digits," >&2
        echo "'.', '_' and '-', and '$DEVICE' is not one." >&2
        exit 2
        ;;
esac
CONFIGFS=/sys/kernel/config/vkms/$DEVICE
RULE=/run/udev/rules.d/99-vkms-seat.rules
tmp=$(mktemp -d)

# What up() has made, one flag per step, so a failure part-way through can put
# the machine back the way it was found. Set as each step succeeds and cleared
# when up() finishes: cleanup() below undoes exactly the steps left set here.
up_device=
up_rule=
up_module=

# Everything configfs holds for this device, innermost first — symlinks before
# the directories they point into, because configfs refuses to remove anything
# still referenced. Shared by down() and by up()'s rollback: a device directory
# left half-built is not merely untidy, it is the state up() refuses to start
# from ("$DEVICE already exists"), so a failure must not leave one behind.
remove_device() {
    local failed=0
    as_root test -d "$CONFIGFS" || return 0
    write "$CONFIGFS/enabled" 0 || true
    local i
    for (( i = 0; i < 8; i++ )); do
        as_root rm -f "$CONFIGFS/planes/plane$i/possible_crtcs/crtc$i" 2>/dev/null || true
        as_root rm -f "$CONFIGFS/encoders/encoder$i/possible_crtcs/crtc$i" 2>/dev/null || true
        as_root rm -f "$CONFIGFS/connectors/connector$i/possible_encoders/encoder$i" 2>/dev/null || true
    done
    for (( i = 0; i < 8; i++ )); do
        as_root test -e "$CONFIGFS/connectors/connector$i" && \
            { as_root rmdir "$CONFIGFS/connectors/connector$i" || failed=1; }
        as_root test -e "$CONFIGFS/encoders/encoder$i" && \
            { as_root rmdir "$CONFIGFS/encoders/encoder$i" || failed=1; }
        as_root test -e "$CONFIGFS/crtcs/crtc$i" && \
            { as_root rmdir "$CONFIGFS/crtcs/crtc$i" || failed=1; }
        as_root test -e "$CONFIGFS/planes/plane$i" && \
            { as_root rmdir "$CONFIGFS/planes/plane$i" || failed=1; }
    done
    as_root test -e "$CONFIGFS" && \
        { as_root rmdir "$CONFIGFS" || failed=1; }
    return "$failed"
}

# Undo up(), and only what up() did: a step it never reached is skipped, so a
# failure at the first one does not unload a module the machine already had, and
# one at the last does not leave a seat rule behind for a card that will never
# appear.
rollback_up() {
    if [ -n "$up_device" ]; then
        remove_device || true
        up_device=
    fi
    if [ -n "$up_rule" ]; then
        as_root rm -f "$RULE" || true
        as_root udevadm control --reload >/dev/null 2>&1 || true
        up_rule=
    fi
    if [ -n "$up_module" ]; then
        as_root modprobe -r vkms >/dev/null 2>&1 || true
        up_module=
    fi
}

# Runs on every exit, including the one set -e takes when a root command fails
# and the one a Ctrl-C takes: anything half-made goes, then the scratch
# directory. The status is kept so a failure still reads as a failure.
cleanup() {
    local status=$?
    if [ -n "$up_device$up_rule$up_module" ]; then
        echo "up: failed part-way through; undoing what it had made." >&2
        rollback_up || true
    fi
    rm -rf "$tmp"
    exit "$status"
}
trap cleanup EXIT

# configfs takes a value from a file, and a shell redirect into a root-owned
# path needs the redirect itself to be root. Writing a temporary file and
# copying it is the way that works through both run0 and sudo.
write() { printf '%s' "$2" >"$tmp/v"; as_root cp "$tmp/v" "$1"; }

cards() { ls -d /sys/class/drm/card[0-9]*/ 2>/dev/null | xargs -n1 basename; }

status() {
    echo "cards:"
    for c in $(cards); do
        case "$c" in
            *-*) continue ;;
        esac
        # No `| grep -q`: with pipefail, grep exiting on its first match
        # sends SIGPIPE to the left-hand side and the pipeline reports that
        # failure, so the test reads backwards. Match on the string instead.
        case "$(readlink -f "/sys/class/drm/$c/device" 2>/dev/null)" in
            *faux*) printf "  %-8s %s\n" "$c" "(virtual)" ;;
            *) printf "  %-8s %s\n" "$c" "(real)" ;;
        esac
    done
    echo "connectors:"
    for s in /sys/class/drm/card*-*/status; do
        [ -r "$s" ] || continue
        printf "  %-20s %s\n" "$(basename "$(dirname "$s")")" "$(cat "$s")"
    done
    # Asked of /sys rather than lsmod, for the same reason: no pipe to be
    # tripped by, and it is the kernel's own answer.
    printf "vkms module: %s\n" "$([ -d /sys/module/vkms ] && echo loaded || echo 'not loaded')"
    printf "seat rule:   %s\n" "$([ -e "$RULE" ] && echo installed || echo absent)"
}

up() {
    local count=${1:-2}
    if [ "$count" -lt 1 ] || [ "$count" -gt 8 ]; then
        echo "between one and eight, please." >&2
        exit 2
    fi

    # Only a module this run loads is unloaded again by a rollback: if vkms was
    # already there, its devices are not ours to take away.
    local module_was_loaded=
    if [ -d /sys/module/vkms ]; then
        module_was_loaded=1
    fi
    as_root modprobe vkms
    if [ -z "$module_was_loaded" ]; then
        up_module=1
    fi
    # The module makes one screen of its own on load — `create_default_dev` —
    # which is not the one this configures and is left alone. Anything wanting
    # only the configured ones can load with create_default_dev=0.

    if [ ! -d /sys/kernel/config/vkms ]; then
        echo "this kernel's vkms has no configfs support, so the number of" >&2
        echo "screens cannot be chosen. It needs roughly 6.13 or newer." >&2
        exit 1
    fi

    if as_root test -d "$CONFIGFS"; then
        echo "$DEVICE already exists; run 'down' first." >&2
        exit 1
    fi

    as_root mkdir "$CONFIGFS"
    up_device=1

    # One CRTC, one encoder, one connector and one plane per screen, wired
    # together. Each piece is a directory and each wiring a symlink; the shape
    # is the same one a real card exposes, which is the point — the compositor
    # cannot tell these apart from hardware.
    local i
    for (( i = 0; i < count; i++ )); do
        as_root mkdir "$CONFIGFS/planes/plane$i"
        as_root mkdir "$CONFIGFS/crtcs/crtc$i"
        as_root mkdir "$CONFIGFS/encoders/encoder$i"
        as_root mkdir "$CONFIGFS/connectors/connector$i"
    done
    for (( i = 0; i < count; i++ )); do
        as_root ln -s "$CONFIGFS/crtcs/crtc$i" "$CONFIGFS/planes/plane$i/possible_crtcs/crtc$i"
        as_root ln -s "$CONFIGFS/crtcs/crtc$i" "$CONFIGFS/encoders/encoder$i/possible_crtcs/crtc$i"
        as_root ln -s "$CONFIGFS/encoders/encoder$i" \
            "$CONFIGFS/connectors/connector$i/possible_encoders/encoder$i"
        # 1 is DRM_PLANE_TYPE_PRIMARY. A CRTC with no primary plane cannot be
        # used for a modeset at all, and the default here is overlay.
        write "$CONFIGFS/planes/plane$i/type" 1
    done

    # So logind will hand the device over.
    #
    # libseat asks logind for the device, and logind refuses one that carries no
    # ID_FOR_SEAT — which a vkms card does not, because it hangs off the faux
    # bus rather than a real one. Without this the compositor opens the card,
    # fails to take DRM master, and carries on in "unprivileged mode": it can
    # read the connectors and never set a mode, so every virtual screen stays
    # black and the only clue is one warning from deep inside Smithay.
    #
    # In /run rather than /etc because /etc/udev/rules.d is read-only on NixOS,
    # and because nothing here should outlive the machine's uptime. Scoped to
    # the faux bus so no real GPU's seat assignment is touched.
    as_root mkdir -p /run/udev/rules.d
    cat >"$tmp/rule" <<'EOF'
# Virtual DRM devices (vkms), so libseat can hand them to a compositor.
# Removed by scripts/virtual-monitors.sh down.
ACTION!="remove", SUBSYSTEM=="drm", KERNEL=="card[0-9]*", DEVPATH=="*/faux/*", \
  TAG+="seat", TAG+="master-of-seat", ENV{ID_FOR_SEAT}="drm-$kernel", ENV{ID_SEAT}="seat0"
EOF
    as_root cp "$tmp/rule" "$RULE"
    up_rule=1
    as_root udevadm control --reload

    write "$CONFIGFS/enabled" 1
    # The rule has to be in place before the device appears for the properties
    # to be applied to it, and the trigger covers the case where it was not.
    as_root udevadm trigger --subsystem-match=drm --action=change
    sleep 2

    echo
    status
    cat <<'NOTES'

Running the compositor against these
------------------------------------
DRM master needs a session with a seat, which a tmux or ssh shell does not
have. Borrow the active one:

  s=$(loginctl list-sessions --no-legend | awk '$4=="seat0"{print $1}' \
      | while read i; do [ "$(loginctl show-session $i -p Active --value)" = yes ] \
      && echo $i; done | head -1)
  nix develop -c env XDG_SESSION_ID=$s XDG_VTNR=$(loginctl show-session $s -p VTNr --value) \
      XDG_SEAT=seat0 ./target/release/viewport --drm --exit-after 30

Two things these cannot do
--------------------------
No render node. Clients are told to allocate on the card they are shown on,
and a vkms card has only a primary node, which a client may not open — so a
compositor whose *primary* GPU is virtual gives every client "failed to get
driver name for fd -1". Keep a real GPU primary and let these be secondary,
which is what happens when VIEWPORT_GPU is left unset.

No Vulkan, and no syncobj. vkcube segfaults on them. glmark2-es2-wayland
works, since it is GLES:

  nix run nixpkgs#glmark2 -- --help   # glmark2-es2-wayland is in the same output

That also means the fifo/commit-timing pacing path cannot be exercised here:
it is Mesa's Vulkan present mode that uses wp_fifo_v1, and a GLES client paces
off frame callbacks instead. Frame-pacing work needs real monitors.
NOTES
    # Reached only when all of the above worked, so there is nothing for the
    # exit trap to undo.
    up_device= up_rule= up_module=
}

# ---------------------------------------------------------------------------
# Hotplug. A vkms connector's status is writable, so a monitor can be pulled
# out and put back under a running compositor — on real DRM, which is the part
# the headless backend cannot imitate. This is how the unplug path was found to
# be missing entirely.
#
# The values are the DRM enum: 1 connected, 2 disconnected. 0 is rejected.
# ---------------------------------------------------------------------------
plug()   { write "$CONFIGFS/connectors/connector${1:-0}/status" 1; echo "connector${1:-0} plugged in"; }
unplug() { write "$CONFIGFS/connectors/connector${1:-0}/status" 2; echo "connector${1:-0} unplugged"; }

down() {
    local failed=0
    remove_device || failed=1

    as_root rm -f "$RULE"
    as_root udevadm control --reload 2>/dev/null || true
    # Takes the module's own default screen with it. Fails harmlessly if
    # something still holds a card, which is worth seeing rather than hiding.
    as_root modprobe -r vkms 2>&1 | head -2 || true
    sleep 1
    echo
    status
    if [ "$failed" -ne 0 ]; then
        echo "down: teardown incomplete; directories remain under $CONFIGFS" >&2
        echo "is a compositor still holding the card? stop it, then 'down' again." >&2
        return 1
    fi
}

case "${1:-}" in
    up) shift; up "${1:-2}" ;;
    down) down ;;
    status) status ;;
    plug) shift; plug "${1:-0}" ;;
    unplug) shift; unplug "${1:-0}" ;;
    *) sed -n '3,15p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
