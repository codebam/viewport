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
# --check verifies three things agree: the checksum, the version the
# committed file's own header names, and the version declared in
# package.json and package-lock.json. The checksum alone ties the file
# to its .sha256, but nothing else stops a vendored file, its header
# and the README table naming three different GSAP versions.
set -euo pipefail

cd "$(dirname "$0")/.."

hash_file=data/shell/vendor/gsap.min.js.sha256

check() {
  local status=0
  sha256sum -c "$hash_file" || status=1

  # The version the committed file says it is: the header block GSAP
  # stamps at the top of dist/gsap.min.js, and redundantly the
  # `gsap.version` it assigns itself.
  local header_version
  header_version="$(sed -n 's/^ \* GSAP \([0-9][0-9.]*\)$/\1/p' data/shell/vendor/gsap.min.js | head -1)"
  local assigned_version
  assigned_version="$(grep -a -o 'te\.version=Gt\.version=Fe\.version="[^"]*"' data/shell/vendor/gsap.min.js | head -1 | sed 's/.*="\(.*\)"$/\1/')"
  if [ "$header_version" != "$assigned_version" ]; then
    echo "vendor-shell-deps: gsap.min.js header is ${header_version:-unset}, gsap.version is ${assigned_version:-unset}" >&2
    status=1
  fi

  # The version the tree declares the dependency at: the spec in
  # package.json (`^3.15.1`) and the version package-lock.json resolved
  # it to. A vendored file newer or older than either is a bump that
  # reached one file and missed the others.
  local declared
  declared="$(sed -n 's/^    "gsap": "[^0-9]*\(.*\)"$/\1/p' package.json | head -1)"
  local locked
  locked="$(sed -n '/"node_modules\/gsap": {/,/^    }$/p' package-lock.json | sed -n 's/^      "version": "\(.*\)",$/\1/p' | head -1)"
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
    sed -n '3,31p' "$0" | sed 's/^# \?//'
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
