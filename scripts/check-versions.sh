#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The version is written in more places than a bump remembers, because
# most of them cannot inherit it from the root manifest: the two crates
# that sit outside the workspace (`viewport-shell-cef` and
# `viewport-shell-servo`, excluded so their engine-only dependency trees
# can carry lock files of their own); the two derivations in flake.nix,
# one per excluded crate; package.json and package-lock.json, whose two
# version fields npm writes independently; and the six AUR recipes under
# packaging/aur, the release surface Arch users install from. Bump one
# and miss another and the mismatch ships: a package reporting a version
# no tag was cut from.
#
#   scripts/check-versions.sh
#
# Exits 0 when every site agrees, 1 naming every place that disagrees.

set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

expected="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)"
if [ -z "$expected" ]; then
  echo "check-versions: no version found in Cargo.toml" >&2
  exit 1
fi

status=0
check_one() {
  local name="$1" found="$2"
  if [ "$found" != "$expected" ]; then
    echo "check-versions: $name is ${found:-unset}, Cargo.toml is $expected" >&2
    status=1
  fi
}

manifest_version() {
  sed -n 's/^version = "\(.*\)"$/\1/p' "$1" | head -1
}

check_one "crates/viewport-shell-cef/Cargo.toml" \
  "$(manifest_version crates/viewport-shell-cef/Cargo.toml)"
check_one "crates/viewport-shell-servo/Cargo.toml" \
  "$(manifest_version crates/viewport-shell-servo/Cargo.toml)"

# The two derivations spell their version identically, so both lines are
# taken — each via the `pname` above it, which also skips the WPE WebKit
# overlay's own version — and both are checked: checking the first twice
# would let the second drift.
mapfile -t flake_versions < <(sed -n '/^          pname = "viewport/{n;s/^          version = "\(.*\)";$/\1/p;}' flake.nix)
if [ "${#flake_versions[@]}" -ne 2 ]; then
  echo "check-versions: expected 2 versions in flake.nix, found ${#flake_versions[@]}" >&2
  status=1
else
  for version in "${flake_versions[@]}"; do
    check_one "flake.nix" "$version"
  done
fi

check_one "package.json" \
  "$(sed -n 's/^  "version": "\(.*\)",$/\1/p' package.json | head -1)"

# package-lock.json carries the project version twice — the top-level
# field and the root package entry — and npm rewrites both on install,
# so either can be left stale by a hand-edit or a partial bump while the
# other still agrees.
check_one "package-lock.json" \
  "$(sed -n 's/^  "version": "\(.*\)",$/\1/p' package-lock.json | head -1)"
check_one "package-lock.json (packages.\"\")" \
  "$(sed -n 's/^      "version": "\(.*\)",$/\1/p' package-lock.json | head -1)"

# The six AUR recipes. The three source recipes pin the release three
# ways: `pkgver=` (what the package claims to be), `_tag=` (the tag it
# was cut from — dead documentation today, since the source line pins
# by `_commit`, but the one human-readable claim of which release this
# is), and `_commit=` (the immutable commit the tag points at). All
# three must agree with Cargo.toml and with each other, or a bump that
# reached Cargo.toml but not the recipes publishes an AUR package
# claiming a version no tag was cut from. Between releases a source
# recipe may instead carry the git-describe form `X.Y.Z.rN.gSHORT`
# (see "Cutting a release" in packaging/aur/README.md); then `_commit`
# must be the full form of the commit SHORT names.
#
# The `-git` twins follow `main` and their `pkgver=` line is a marker
# makepkg rewrites via `pkgver()` at build time, so only its release
# prefix — the part that names the tag it describes from — is checked;
# the `.rN.gSHORT` tail is whatever the last builder saw, by
# construction.
tag_commit="$(git rev-parse -q --verify "refs/tags/v${expected}^{commit}" 2>/dev/null || true)"
aur_commit=""
for recipe in viewport-chromium viewport-webkitgtk viewport-wpe; do
  pkgbuild="packaging/aur/$recipe/PKGBUILD"
  pkgver_found="$(sed -n 's/^pkgver=\(.*\)$/\1/p' "$pkgbuild" | head -1)"
  commit="$(sed -n 's/^_commit=\(.*\)$/\1/p' "$pkgbuild" | head -1)"

  check_one "$pkgbuild (_tag)" \
    "$(sed -n 's/^_tag=v\(.*\)$/\1/p' "$pkgbuild" | head -1)"

  case "$pkgver_found" in
    "$expected")
      # At a release `_commit` is the commit the tag points at. Where
      # the tag is present locally, hold it to that; a shallow CI
      # checkout without tags still gets every other check here.
      if [ -n "$tag_commit" ] && [ "$commit" != "$tag_commit" ]; then
        echo "check-versions: $pkgbuild (_commit) is ${commit:-unset}, v$expected points at $tag_commit" >&2
        status=1
      fi
      ;;
    "$expected".r*.g*)
      short="$(printf '%s' "$pkgver_found" | sed 's/.*\.g//')"
      case "$commit" in
        "$short"*) ;;
        *)
          echo "check-versions: $pkgbuild (_commit) is ${commit:-unset}, pkgver names commit $short" >&2
          status=1
          ;;
      esac
      ;;
    *)
      echo "check-versions: $pkgbuild (pkgver) is ${pkgver_found:-unset}, expected $expected or ${expected}.r<N>.g<short> (Cargo.toml is $expected)" >&2
      status=1
      ;;
  esac

  if [ -z "$commit" ]; then
    echo "check-versions: $pkgbuild has no _commit" >&2
    status=1
  elif [ -n "$aur_commit" ] && [ "$commit" != "$aur_commit" ]; then
    echo "check-versions: $pkgbuild (_commit) is $commit, expected $aur_commit (the other source recipes)" >&2
    status=1
  else
    aur_commit="$commit"
  fi
done

for recipe in viewport-chromium-git viewport-webkitgtk-git viewport-wpe-git; do
  pkgbuild="packaging/aur/$recipe/PKGBUILD"
  marker="$(sed -n 's/^pkgver=\(.*\)$/\1/p' "$pkgbuild" | head -1)"
  case "$marker" in
    "$expected".r*.g*) ;;
    *)
      echo "check-versions: $pkgbuild (pkgver) is ${marker:-unset}, expected ${expected}.r<N>.g<short> (Cargo.toml is $expected)" >&2
      status=1
      ;;
  esac
done

exit "$status"
