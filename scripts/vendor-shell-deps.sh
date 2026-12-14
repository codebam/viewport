#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# Refresh data/shell/vendor from node_modules, or check the committed copy.
#
# The shell is a file:// page with no bundler and no network: every <script>
# it names has to exist beside it on disk, and the Nix build and the Arch
# PKGBUILDs all install data/shell with a plain `cp -r`. So the dependency is
# declared in package.json — that is where the version lives and where npm
# audits it — and the built file is committed, because neither the build
# sandbox nor a running desktop can fetch it.
#
# Run after changing a version in package.json:
#
#   npm install && npm run vendor
#
# and commit what changes under data/shell/vendor. That writes both
# gsap.min.js and the gsap.min.js.sha256 file CI verifies, so the two cannot
# drift apart unnoticed.
#
# Verify the committed copy without node_modules:
#
#   scripts/vendor-shell-deps.sh --check
#
# --check verifies four things agree: the checksum, the version the
# committed file's own header names, the `gsap.version` it assigns
# itself, and the version declared in package.json and package-lock.json.
# The checksum alone ties the file to its .sha256, but nothing else stops
# a vendored file, its header and the README table naming three different
# GSAP versions. Both JSON files are parsed rather than matched
# line-wise: npm owns their indentation, and a `version` line is not the
# root package's merely because it is the first one in the file. python3
# (>= 3.11) does the parsing; the vendoring path does not need it, and
# --check names it when it is missing.
set -euo pipefail

cd "$(dirname "$0")/.."

hash_file=data/shell/vendor/gsap.min.js.sha256

# json_string <file> <key>... — the string at that key path in a JSON
# file, or empty (with the reason on stderr) when the file does not
# parse or the path is not a string. `packages ""` reaches the root
# package of a lockfile with no special case, and indentation, key order
# and a missing trailing comma are formatting rather than structure.
json_string() {
  python3 - "$@" <<'PY'
import json
import sys

path, keys = sys.argv[1], sys.argv[2:]
try:
    with open(path, encoding="utf-8") as handle:
        node = json.load(handle)
    for key in keys:
        node = node[key]
except Exception as exc:  # unreadable, unparseable, or an absent key
    print(f"vendor-shell-deps: {path}: {exc}", file=sys.stderr)
    print()
    sys.exit(0)
print(node if isinstance(node, str) else "")
PY
}

check() {
  if ! command -v python3 >/dev/null 2>&1; then
    echo "vendor-shell-deps: python3 is required to parse package.json and package-lock.json" >&2
    exit 1
  fi

  local status=0
  sha256sum -c "$hash_file" || status=1

  # The version the committed file says it is: the header block GSAP
  # stamps at the top of dist/gsap.min.js, and redundantly the
  # `gsap.version` it assigns itself. That assignment is minified, so the
  # identifiers on either side of the `=` are whatever the mangler chose
  # for the release — 3.15.1 ships `te.version=Gt.version=Fe.version=`
  # and the next one need not — so only the shape is relied on: every
  # `<name>.version="X"` literal in the bundle, all naming the same
  # version.
  local header_version
  header_version="$(sed -n 's/^ \* GSAP \([0-9][0-9.]*\)$/\1/p' data/shell/vendor/gsap.min.js | head -1)"
  local assigned version
  local -a assigned_versions=()
  assigned="$(grep -a -o '[A-Za-z_$][A-Za-z0-9_$]*\.version="[^"]*"' data/shell/vendor/gsap.min.js \
    | sed 's/.*="\([^"]*\)"$/\1/' | sort -u)" || true
  while IFS= read -r version; do
    [ -n "$version" ] || continue
    assigned_versions+=("$version")
  done <<< "$assigned"
  if [ "${#assigned_versions[@]}" -ne 1 ]; then
    echo "vendor-shell-deps: gsap.min.js assigns ${#assigned_versions[@]} versions (${assigned_versions[*]:-none}), expected exactly one" >&2
    status=1
  fi
  local assigned_version="${assigned_versions[0]:-}"
  if [ "$header_version" != "$assigned_version" ]; then
    echo "vendor-shell-deps: gsap.min.js header is ${header_version:-unset}, gsap.version is ${assigned_version:-unset}" >&2
    status=1
  fi

  # The version the tree declares the dependency at: the spec in
  # package.json (`^3.15.1`) and the version package-lock.json resolved
  # it to. A vendored file newer or older than either is a bump that
  # reached one file and missed the others.
  local declared locked
  declared="$(json_string package.json dependencies gsap)"
  declared="${declared#"${declared%%[0-9]*}"}"
  locked="$(json_string package-lock.json packages node_modules/gsap version)"
  if [ "$header_version" != "$declared" ]; then
    echo "vendor-shell-deps: gsap.min.js is ${header_version:-unset}, package.json declares ${declared:-unset}" >&2
    status=1
  fi
  if [ "$header_version" != "$locked" ]; then
    echo "vendor-shell-deps: gsap.min.js is ${header_version:-unset}, package-lock.json resolved ${locked:-unset}" >&2
    status=1
  fi

  # The version the README table claims ships here — a hand-written
  # copy of the same fact, and the one that drifted first: the table
  # said 3.15.0 over a file that was already 3.15.1.
  local readme_version
  readme_version="$(sed -n '/`gsap\.min\.js`/s/^|[^|]*|[^|]*| *\([^ ][^|]*[^ |]\) *|.*/\1/p' data/shell/vendor/README.md | head -1)"
  if [ "$readme_version" != "$header_version" ]; then
    echo "vendor-shell-deps: data/shell/vendor/README.md says gsap ${readme_version:-unset}, gsap.min.js is ${header_version:-unset}" >&2
    echo "vendor-shell-deps: update the table so it names the shipped version" >&2
    status=1
  fi

  return "$status"
}

case "${1:-}" in
  --check)
    check
    exit 0
    ;;
  -h|--help)
    # The header comment, and only it: the block runs from line 3 to the
    # first line that is not a comment, so it cannot go stale when a
    # sentence is added above `set -euo pipefail`.
    awk 'NR < 3 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"
    exit 0
    ;;
  "")
    ;;
  *)
    echo "usage: $0 [--check]" >&2
    exit 2
    ;;
esac

if [ ! -d node_modules/gsap ]; then
  echo "node_modules/gsap is missing — run 'npm install' first" >&2
  exit 1
fi

mkdir -p data/shell/vendor

version=$(node -p 'require("./node_modules/gsap/package.json").version')
# 0644 explicitly: the vendored file is data, not an executable, and a source
# checkout with a laxer umask must not be able to change that in the commit.
install -m 0644 node_modules/gsap/dist/gsap.min.js data/shell/vendor/gsap.min.js
sha256sum data/shell/vendor/gsap.min.js > "$hash_file"
chmod 0644 "$hash_file"

echo "vendored gsap ${version} -> data/shell/vendor/gsap.min.js"
echo "wrote $hash_file (CI verifies this)"
echo "note: data/shell/vendor/README.md names the GSAP version by hand — update its table if it changed"
