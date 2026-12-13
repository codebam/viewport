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
#
# Every site is read structurally, not pattern-matched. The Cargo
# manifests are parsed as TOML and the JSON ones as JSON, so which
# `version` is the package's is a question of tables and keys —
# `[workspace.package].version` in the root, `[package].version` in the
# excluded crates, the top-level and root-package fields in the JSON
# files — and a dependency's `version` line, a reindented manifest or a
# field that happens to be last (no trailing comma) cannot aim the gate
# at the wrong string. flake.nix has no parser to borrow, so its two
# derivations are read as attrsets: the string-literal `version` in the
# same `{ ... }` block as the `pname` that names the package, at any
# indent and in either order, with comments and string contents
# excluded. The PKGBUILDs are sourced, as makepkg sources them, so
# their quoting is bash's business rather than a pattern's. python3
# (>= 3.11, for tomllib) does the parsing; it is present on every
# runner this gate runs on, and the gate names it when it is not.

set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

if ! command -v python3 >/dev/null 2>&1; then
  echo "check-versions: python3 (>= 3.11) is required to parse the versioned manifests" >&2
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

# toml_version <file> <key>... — the string at that key path, or empty
# (with the reason on stderr) when the file does not parse or the path
# is not a string. Parse, don't grep: `[dependencies]` tables carry
# `version` lines of their own, and where they sit in the file is free.
toml_version() {
  python3 - "$@" <<'PY'
import sys

path, keys = sys.argv[1], sys.argv[2:]
try:
    import tomllib

    with open(path, "rb") as fh:
        node = tomllib.load(fh)
    for key in keys:
        node = node[key]
except Exception as exc:  # unreadable, unparseable, or an absent key
    print(f"check-versions: {path}: {exc}", file=sys.stderr)
    print()
    sys.exit(0)
print(node if isinstance(node, str) else "")
PY
}

# json_version <file> <key>... — the same, for JSON. Keys are argv, so
# the lockfile's root package is `packages ""` with no special case,
# and indent or a missing trailing comma is formatting, not structure.
json_version() {
  python3 - "$@" <<'PY'
import json
import sys

path, keys = sys.argv[1], sys.argv[2:]
try:
    with open(path, encoding="utf-8") as fh:
        node = json.load(fh)
    for key in keys:
        node = node[key]
except Exception as exc:  # unreadable, unparseable, or an absent key
    print(f"check-versions: {path}: {exc}", file=sys.stderr)
    print()
    sys.exit(0)
print(node if isinstance(node, str) else "")
PY
}

# flake_versions — the literal `version` of each attrset whose literal
# `pname` starts with "viewport", one per line. A small lexer over the
# Nix subset these derivations use, not a line pattern: comments (# to
# end of line, and /* ... */) and indented-string ('' ... '') bodies
# are dropped first, so a version mentioned in either cannot be taken
# for one that is set; then a `pname` is paired with the nearest
# literal `version` at the same brace depth without the depth ever
# dropping below it in between — the same `{ ... }` block, at any
# indent, in either order. Non-literal values (`workspaceVersion`,
# `wpewebkitVersion`, a bare `name`) are invisible, which keeps the
# WPE overlay and the crane derivations out, and braces inside
# double-quoted strings move no depth.
flake_versions() {
  python3 - <<'PY'
import re

text = open("flake.nix", encoding="utf-8").read()

# Drop comments and indented-string bodies; keep the rest, double-quoted
# strings included, so their literals stay readable.
out = []
i, n = 0, len(text)
while i < n:
    if text.startswith("/*", i):
        end = text.find("*/", i + 2)
        i = n if end < 0 else end + 2
        out.append(" ")
    elif text[i] == "#":
        end = text.find("\n", i)
        i = n if end < 0 else end
        out.append(" ")
    elif text.startswith("''", i):
        i += 2
        out.append(" ")
        while i < n:
            if text.startswith("'''", i):  # escaped '' inside the string
                i += 3
            elif text.startswith("''", i):
                i += 2
                break
            else:
                i += 1
    elif text[i] == '"':
        j = i + 1
        while j < n:
            if text[j] == "\\":
                j += 2
            elif text[j] == '"':
                j += 1
                break
            else:
                j += 1
        out.append(text[i:j])
        i = j
    else:
        out.append(text[i])
        i += 1
stripped = "".join(out)

# Brace depth before every offset, and the spans of the double-quoted
# strings (whose braces, and any assignment-shaped text, must not count).
depth_at = [0] * (len(stripped) + 1)
spans = []
depth = 0
i, n = 0, len(stripped)
while i < n:
    depth_at[i] = depth
    if stripped[i] == '"':
        j = i + 1
        while j < n:
            depth_at[j] = depth
            if stripped[j] == "\\":
                depth_at[j + 1] = depth
                j += 2
            elif stripped[j] == '"':
                j += 1
                break
            else:
                j += 1
        spans.append((i, j))
        i = j
        continue
    if stripped[i] == "{":
        depth += 1
    elif stripped[i] == "}" and depth:
        depth -= 1
    i += 1
depth_at[n] = depth


def in_string(pos):
    return any(start <= pos < end for start, end in spans)


assign = re.compile(r'(?<![\w.])(pname|version)\s*=\s*"((?:[^"\\]|\\.)*)"')
found = [
    (m.start(), depth_at[m.start()], m.group(1),
     m.group(2).replace('\\"', '"').replace("\\\\", "\\"))
    for m in assign.finditer(stripped)
    if not in_string(m.start())
]

versions = []
taken = set()
for idx, (pos, dep, attr, value) in enumerate(found):
    if attr != "pname" or not value.startswith("viewport"):
        continue

    def same_block(j):
        cpos, cdep = found[j][0], found[j][1]
        if cdep != dep:
            return False
        lo, hi = (pos, cpos) if pos < cpos else (cpos, pos)
        return min(depth_at[lo:hi + 1]) >= dep

    candidates = [j for j in range(len(found))
                  if found[j][2] == "version" and j not in taken
                  and same_block(j)]
    if not candidates:
        continue
    after = [j for j in candidates if j > idx]
    pick = min(after) if after else max(candidates)
    taken.add(pick)
    versions.append(found[pick][3])

print("\n".join(versions))
PY
}

# pkgbuild_var <recipe> <variable> — the variable's value with the
# recipe sourced, as makepkg sources it, in a subshell so the recipe's
# functions and top-level commands cannot leak into this script; an
# unset name (a `-git` recipe's `_tag`, say) prints empty.
pkgbuild_var() {
  local file="$1" var="$2"
  (
    set +eu
    . "./$file" >/dev/null 2>&1 || true
    printf '%s' "${!var:-}"
  )
}

expected="$(toml_version Cargo.toml workspace package version)"
if [ -z "$expected" ]; then
  echo "check-versions: no version found in Cargo.toml" >&2
  exit 1
fi

check_one "crates/viewport-shell-cef/Cargo.toml" \
  "$(toml_version crates/viewport-shell-cef/Cargo.toml package version)"
check_one "crates/viewport-shell-servo/Cargo.toml" \
  "$(toml_version crates/viewport-shell-servo/Cargo.toml package version)"

# The two derivations spell their version identically, so both literals
# are taken — each via the `pname` in its own attrset, which also skips
# the WPE WebKit overlay's own version — and both are checked: checking
# the first twice would let the second drift.
mapfile -t flake_found < <(flake_versions)
if [ "${#flake_found[@]}" -ne 2 ]; then
  echo "check-versions: expected 2 versions in flake.nix, found ${#flake_found[@]}" >&2
  status=1
else
  for version in "${flake_found[@]}"; do
    check_one "flake.nix" "$version"
  done
fi

check_one "package.json" \
  "$(json_version package.json version)"

# package-lock.json carries the project version twice — the top-level
# field and the root package entry — and npm rewrites both on install,
# so either can be left stale by a hand-edit or a partial bump while the
# other still agrees.
check_one "package-lock.json" \
  "$(json_version package-lock.json version)"
check_one "package-lock.json (packages.\"\")" \
  "$(json_version package-lock.json packages "" version)"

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
  pkgver_found="$(pkgbuild_var "$pkgbuild" pkgver)"
  commit="$(pkgbuild_var "$pkgbuild" _commit)"

  tag="$(pkgbuild_var "$pkgbuild" _tag)"
  check_one "$pkgbuild (_tag)" "${tag#v}"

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
  marker="$(pkgbuild_var "$pkgbuild" pkgver)"
  case "$marker" in
    "$expected".r*.g*) ;;
    *)
      echo "check-versions: $pkgbuild (pkgver) is ${marker:-unset}, expected ${expected}.r<N>.g<short> (Cargo.toml is $expected)" >&2
      status=1
      ;;
  esac
done

exit "$status"
