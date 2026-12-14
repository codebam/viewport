#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The Arch package, on Arch, in a window.
#
#   ./scripts/arch-vm.sh                     # newest package under packaging/out
#   ./scripts/arch-vm.sh --variant chromium   # or --variant viewport-wpe-git
#   ./scripts/arch-vm.sh --package ~/viewport-wpe-0.1.5-1-x86_64.pkg.tar.zst
#   ./scripts/arch-vm.sh --shell                 # a login shell, no compositor
#   ./scripts/arch-vm.sh --url https://example.com   # a page rather than the shell
#   ./scripts/arch-vm.sh --screens 2                 # two virtual monitors
#   ARCHVM_SHA256=<sha256> ./scripts/arch-vm.sh      # verified image download
#
# `nix run .#vm` boots this compositor on NixOS, which proves the flake and
# nothing about the three PKGBUILDs beside it. Those declare their own
# dependencies against Arch's repositories, install their own wrapper, and are
# the thing an Arch user actually gets — and until now the only way to find out
# whether that worked was to have an Arch machine.
#
# So: an Arch cloud image, the built package handed to it, `pacman -U`, and the
# compositor started on tty1 with a real DRM device under it. Everything the
# package declares is resolved by pacman from the network the same way it would
# be on a real install, which is the half of the packaging that a container
# build cannot check — makepkg only needs the *build* dependencies to exist.
#
# Nothing is installed on the host. qemu and cloud-localds come from nixpkgs
# for the length of the run; the image and its overlay live in a cache
# directory and can be deleted.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cache=${XDG_CACHE_HOME:-$HOME/.cache}/viewport/arch-vm

# The rolling image, which is the point: a package that installs against last
# month's Arch and not today's is a package that is broken, and pinning a
# snapshot here would hide exactly that.
image_url=https://geo.mirror.pkgbuild.com/images/latest/Arch-Linux-x86_64-cloudimg.qcow2

# The image's SHA-256, when the caller pins one. With ARCHVM_SHA256 set, both a
# freshly downloaded image and any cached copy from an earlier run must match
# it exactly, or the script refuses to boot anything. Without it the image is
# trusted to HTTPS and the mirror, which authenticates the transport but not
# the artifact, so the script warns rather than pretending that is a pin.
image_sha256=${ARCHVM_SHA256:-}
image_sha256=${image_sha256#sha256:}

sha256_of() {
    sha256sum "$1" | cut -d' ' -f1
}

verify_image() {
    local file=$1 actual
    actual=$(sha256_of "$file")
    if [ "$actual" != "$image_sha256" ]; then
        echo "error: $file does not match ARCHVM_SHA256" >&2
        echo "  expected: $image_sha256" >&2
        echo "  actual:   $actual" >&2
        exit 1
    fi
    echo "cloud image digest verified: $actual" >&2
}

variant=
package=
memory=6144
cores=4
shell_only=0
fresh=0
backend=
url=
url_span=0
screens=1

while [ $# -gt 0 ]; do
    case "$1" in
        --variant)
            [ $# -ge 2 ] || { echo "--variant needs an argument" >&2; exit 2; }
            variant=$2; shift 2 ;;
        --package)
            [ $# -ge 2 ] || { echo "--package needs an argument" >&2; exit 2; }
            package=$2; shift 2 ;;
        --backend)
            [ $# -ge 2 ] || { echo "--backend needs an argument" >&2; exit 2; }
            backend=$2; shift 2 ;;
        # Passed through to the compositor. `--url` on a machine with one
        # screen is that page as the desktop, which is the shape this VM can
        # show: it has a single virtual display, so the two-monitor split that
        # `--url` produces on a real desk cannot be exercised in here.
        --url)
            [ $# -ge 2 ] || { echo "--url needs an argument" >&2; exit 2; }
            url=$2; shift 2 ;;
        --url-span) url_span=1; shift ;;
        # How many connectors virtio-gpu offers. Most of what goes wrong in
        # this compositor goes wrong on the second screen, and this is the
        # nearest thing to one that does not need hardware.
        #
        # It is not sufficient on its own, measured: with `--screens 2` the
        # guest sees Virtual-2 and the compositor logs only Virtual-1, because
        # QEMU leaves the extra connector *disconnected* until its display
        # frontend brings the head up. Forcing it — `echo on >
        # /sys/kernel/debug/dri/0/Virtual-2/force` in the guest, or
        # `video=Virtual-2:1280x1024e` on the kernel command line — is the
        # missing half, and neither is wired up here yet.
        # scripts/virtual-monitors.sh is the same idea on hardware, and works.
        --screens)
            [ $# -ge 2 ] || { echo "--screens needs an argument" >&2; exit 2; }
            screens=$2; shift 2 ;;
        --memory)
            [ $# -ge 2 ] || { echo "--memory needs an argument" >&2; exit 2; }
            memory=$2; shift 2 ;;
        --cores)
            [ $# -ge 2 ] || { echo "--cores needs an argument" >&2; exit 2; }
            cores=$2; shift 2 ;;
        --shell) shell_only=1; shift ;;
        # Kept for compatibility: the overlay is recreated on every run now
        # (see below), so --fresh no longer changes anything. It still never
        # touches the base image, because re-downloading 500 MB to undo a bad
        # `pacman -U` is not a reset, it is a punishment.
        --fresh) fresh=1; shift ;;
        -h|--help) sed -n '3,28p' "$0" | sed 's/^# \?//'; exit 0 ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
done

# The package to install. Named, or the newest built one — and never a -debug
# package, which is the larger of the two files makepkg leaves behind and
# installs no compositor at all.
if [ -z "$package" ]; then
    search=$here/packaging/out
    # The build script writes to a directory named after the package, so an
    # engine given on its own is the source recipe for it.
    [ -n "$variant" ] && search=$search/viewport-${variant#viewport-}
    package=$(find "$search" -name '*.pkg.tar.zst' ! -name '*-debug-*' \
        -printf '%T@ %p\n' 2>/dev/null | sort -rn | head -1 | cut -d' ' -f2- || true)
fi
if [ -z "$package" ] || [ ! -f "$package" ]; then
    echo "no package to install." >&2
    echo "build one first:" >&2
    echo "    ./packaging/build-in-container.sh ${variant:-wpe}" >&2
    exit 1
fi
package=$(cd "$(dirname "$package")" && pwd)/$(basename "$package")
echo "installing $(basename "$package")" >&2

# qemu and cloud-localds for the length of the run. Fetched rather than
# required, for the same reason bench-vkcube.sh fetches vkcube: this is a
# development machine's tool and making it a dependency of anything would be
# wrong.
if ! command -v qemu-system-x86_64 >/dev/null || ! command -v cloud-localds >/dev/null; then
    echo "fetching qemu and cloud-utils..." >&2
    # Rebuilt rather than "$@": the package has already been resolved to a path
    # by now, and re-running the search inside the nix shell would find it
    # again for no reason and differently if something was built meanwhile.
    again=(--package "$package" --memory "$memory" --cores "$cores")
    [ -n "$variant" ] && again+=(--variant "$variant")
    [ -n "$backend" ] && again+=(--backend "$backend")
    [ -n "$url" ] && again+=(--url "$url")
    [ "$url_span" = 1 ] && again+=(--url-span)
    again+=(--screens "$screens")
    [ "$shell_only" = 1 ] && again+=(--shell)
    [ "$fresh" = 1 ] && again+=(--fresh)
    exec nix shell nixpkgs#qemu nixpkgs#cloud-utils --command "$0" "${again[@]}"
fi

if [ -n "$image_sha256" ]; then
    echo "ARCHVM_SHA256 is set; the Arch cloud image will be digest-verified." >&2
else
    echo "WARNING: ARCHVM_SHA256 is not set. The Arch cloud image is downloaded" >&2
    echo "         over TLS but is not pinned to a digest, so a substituted or" >&2
    echo "         corrupted image would not be detected. Set ARCHVM_SHA256 to" >&2
    echo "         the image's SHA-256 to make this run refuse one." >&2
fi

mkdir -p "$cache"
# Serialise runs on the shared cache: overlay recreation, seed.iso and the
# xchg rm -rf below race with a running VM otherwise. Held until exit; the
# descriptor is released by the kernel on any exit path.
exec 200>"$cache/.vm.lock"
flock 200
base=$cache/arch-base.qcow2
if [ ! -f "$base" ]; then
    echo "downloading the Arch cloud image (about 500 MB, once)..." >&2
    trap 'rm -f "$base.part"' EXIT
    curl -L --fail --progress-bar -o "$base.part" "$image_url"
    # Verify the partial file before it becomes the cached base, so a bad
    # download is never mistaken for one this script has already accepted.
    [ -z "$image_sha256" ] || verify_image "$base.part"
    mv "$base.part" "$base"
    trap - EXIT
fi
# A cached base is as much a supply-chain input as a download: check it too.
[ -z "$image_sha256" ] || verify_image "$base"

# A fresh copy-on-write layer per run: this exists to find out what
# installing the package does to a clean machine, and the second run of a
# script that kept its disk would be testing an upgrade instead. It would
# not even install the new package — cloud-init runs runcmd once per
# instance, and meta-data below pins one instance-id, so a reused overlay
# boots the previous run's package and passes it off as this one's. The
# base image is the only thing kept between runs.
overlay=$cache/arch-overlay.qcow2
rm -f "$overlay"
qemu-img create -q -f qcow2 -F qcow2 -b "$base" "$overlay" 32G

# cloud-init does the install, because the alternative is typing it. The
# package arrives over 9p rather than baked into the image, so rebuilding it
# and running this again does not touch the disk at all.
seed=$cache/seed.iso
# Emptied per run: a log from the last boot read as this one's is worse
# than no log at all.
xchg=$cache/xchg
rm -rf "$xchg"; mkdir -p "$xchg"
# Private to whoever launched the VM, on the host side. QEMU runs as that
# same user, so its 9p server can still reach the directory; no other host
# user can. The guest is let in by the mount option in runcmd below, never
# by loosening this directory: with security_model=none a guest-side
# world-writable chmod is a host-side world-writable chmod on this very
# directory.
chmod 0700 "$xchg"
userdata=$cache/user-data

# What tty1 does after logging in. Built here rather than edited into the file
# afterwards: the `--shell` case used to be a sed over the generated YAML, and
# an `if` replaced by a comment leaves its own `fi` behind.
if [ "$shell_only" = 1 ]; then
    # Install the package and stop, which is what to run when the question is
    # about the packaging rather than about whether the desktop comes up.
    launcher='        : # --shell: not starting the compositor'
else
    # Worked out before the string rather than inside it: a `$(...)` whose
    # command is false takes the assignment's exit status with it, and under
    # `set -e` that ends the script here with nothing said.
    # Quote each argument for the guest shell with %q: a URL may contain
    # &, spaces, ; or quotes, which interpolated raw would break the
    # launcher or inject into it.
    launcher_args=(viewport)
    [ -n "$backend" ] && launcher_args+=(--shell-backend "$backend")
    [ -n "$url" ] && launcher_args+=(--url "$url")
    [ "$url_span" = 1 ] && launcher_args+=(--url-span)
    printf -v launcher_cmd '%q ' "${launcher_args[@]}"
    launcher="        if [ -x /usr/bin/viewport ]; then
          exec $launcher_cmd 2>&1 \\
            | tee /mnt/xchg/viewport.log
        else
          echo 'no /usr/bin/viewport: the package installed no compositor.' >&2
        fi"
fi
cat > "$userdata" <<EOF
#cloud-config
users:
  - name: viewport
    groups: [wheel, seat, video, input]
    sudo: ["ALL=(ALL) NOPASSWD:ALL"]
    lock_passwd: false
    # Set so tty2 onwards is usable when the compositor does not come up, which
    # is the only reason anyone would want to log in here by hand.
    plain_text_passwd: viewport
    shell: /bin/bash
ssh_pwauth: false
disable_root: true

write_files:
  - path: /etc/systemd/system/getty@tty1.service.d/autologin.conf
    content: |
      [Service]
      ExecStart=
      ExecStart=-/sbin/agetty --autologin viewport --noclear %I \$TERM
  # In /etc/profile.d rather than the user's ~/.bash_profile, which is where
  # this started and did not run: cloud-init creates the user around the same
  # time it writes files, and a home directory that already exists is a home
  # directory useradd will not populate from /etc/skel — so which of the two
  # ~/.bash_profile survives depends on ordering nobody should have to know.
  # /etc/profile sources this for every login shell, and owns no such race.
  - path: /etc/profile.d/viewport.sh
    permissions: '0644'
    content: |
      # tty1 only: the other VTs stay a shell, which is where to look when the
      # compositor does not start.
      if [ "\$(tty)" = /dev/tty1 ]; then
        # pam_systemd normally creates this and exports it, but a session
        # without it leaves the compositor nowhere to put its socket.
        # Derive it from the logged-in user's own uid rather than assuming
        # the guest's first user has a fixed one: cloud-init assigns the
        # uid, and runcmd below creates the directory as root so that
        # /run/user/<uid> exists even when this user could not create it.
        if [ -z "\${XDG_RUNTIME_DIR:-}" ]; then
          XDG_RUNTIME_DIR=/run/user/\$(id -u)
          export XDG_RUNTIME_DIR
          mkdir -p "\$XDG_RUNTIME_DIR"
          chmod 0700 "\$XDG_RUNTIME_DIR"
        fi
$launcher
      fi

runcmd:
  # The package, over 9p. Not a repository: this is a file built minutes ago
  # and the whole point is to install *that* file.
  - [ mkdir, -p, /mnt/pkgs, /mnt/xchg ]
  # The runtime directory, resolved from the account cloud-init created
  # above rather than naming a uid. The first user on an image need not
  # have a fixed one on every image, and a hardcoded uid in a tmpfiles
  # entry silently creates the wrong user's directory — or, on an image
  # whose first user is somebody else, nobody's. Root creates it here so
  # the profile.d fallback above has a /run/user/<uid> to use even when
  # that directory does not exist yet for the user to create it in.
  - [sh, -c, 'install -d -m 0700 -o viewport -g viewport "/run/user/\$(id -u viewport)"']
  - [ mount, -t, 9p, -o, "trans=virtio,ro,version=9p2000.L", pkgs, /mnt/pkgs ]
  # Writable, and shared with whoever started the VM. The compositor's log is
  # on tty1, which is a screen that has already gone black by the time there is
  # anything worth reading on it; this is the copy that can be read from
  # outside while it is still running. nix/vm.nix uses QEMU's own xchg share
  # for the same reason.
  #
  # access=any is what lets the viewport user — not root, who mounts this —
  # write the log, and it is also why there is no world-writable chmod here
  # any more: with security_model=none that chmod lands on the host
  # directory itself, leaving a world-writable directory in the host's
  # cache for any local user to write into. The host directory stays 0700
  # (see xchg above); this mount option grants guest-side access without
  # touching it.
  - [ mount, -t, 9p, -o, "trans=virtio,version=9p2000.L,access=any", xchg, /mnt/xchg ]
  # -Sy before -U so pacman can resolve what the package declares. This is the
  # part a container build never checks: makepkg needs the build dependencies
  # to exist, and says nothing about whether the runtime ones do.
  - [ pacman, -Sy, --noconfirm ]
  # `mesa` carries the virgl driver, which is what makes OpenGL in here the
  # host's GPU rather than llvmpipe: the compositor's EGL comes up on
  # /dev/dri/card0 through GBM and draws with virgl.
  #
  # `vulkan-virtio` rather than `vulkan-swrast`, which is the difference
  # between hardware Vulkan and none: Venus needs the host to offer it
  # (virtio-gpu-gl with venus, blob and hostmem all on), and where it is not
  # offered nothing loads and the compositor draws with OpenGL, which is
  # correct here. lavapipe
  # would load, own no DRM node, drive no display, and do every shell-frame
  # copy on the CPU, which is the software rendering worth not having.
  - [ pacman, -S, --noconfirm, --needed, mesa, vulkan-virtio, foot, vulkan-tools, mesa-utils ]
  # The bar draws its icons in a Nerd Font, named in data/shell/shell.css as
  # fontconfig reports them. An optdepend of the package rather than a
  # dependency, because a desktop with boxes where the icons go is still a
  # desktop — but a screenshot of one proves nothing, so the VM installs them.
  - [ pacman, -S, --noconfirm, --needed, ttf-firacode-nerd, ttf-nerd-fonts-symbols ]
  # The compositor: the one file resolved above, by name.
  #
  # Not a glob over the share. The whole directory is exported over 9p, so a
  # tree that has built two engines — or the same engine twice — offers pacman
  # several packages that all provide viewport, and it refuses the lot on the
  # conflict. Naming the file is also what keeps the 79 MB of detached debug
  # symbols out, which installs a package with no compositor in it and takes
  # longer to do it than everything above put together.
  - [ pacman, -U, --noconfirm, "/mnt/pkgs/$(basename "$package")" ]
  - [ systemctl, enable, --now, seatd ]
  - [ systemctl, restart, getty@tty1 ]

final_message: "the package is installed; tty1 has the compositor"
EOF

cat > "$cache/meta-data" <<'EOF'
instance-id: viewport-arch-vm
local-hostname: viewport-arch
EOF

cloud-localds "$seed" "$userdata" "$cache/meta-data"

# `-vga none` first: QEMU adds its default VGA regardless, and a guest with two
# display devices binds the wrong one. See nix/vm.nix, which has the same line
# for the same reason.
#
# `-cpu host` needs KVM; without it this falls back to emulation, which boots
# but paints a desktop far too slowly to judge anything by.
accel=tcg
cpu=max
[ -w /dev/kvm ] && { accel=kvm; cpu=host; }
[ "$accel" = tcg ] && echo "! no /dev/kvm: this will be slow" >&2

exec qemu-system-x86_64 \
    -machine "accel=$accel" -cpu "$cpu" \
    -m "$memory" -smp "$cores" \
    -name viewport-arch \
    -drive "if=virtio,format=qcow2,file=$overlay" \
    -drive "if=virtio,format=raw,file=$seed,readonly=on" \
    -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
    -virtfs "local,path=$(dirname "$package"),mount_tag=pkgs,security_model=none,readonly=on" \
    -virtfs "local,path=$xchg,mount_tag=xchg,security_model=none" \
    -device virtio-rng-pci \
    -device virtio-keyboard -usb -device usb-tablet \
    -vga none -device "virtio-vga-gl,max_outputs=$screens" \
    -display gtk,gl=on,show-cursor=on \
    -serial stdio
