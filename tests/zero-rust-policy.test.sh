#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Assert that the repository contains zero Rust source or Cargo manifest/lock files.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
found="$(find "$root" \
    -not -path "$root/.git/*" \
    -not -path "$root/.blood/*" \
    -not -path "$root/build/*" \
    \( -name '*.rs' -o -name 'Cargo.toml' -o -name 'Cargo.lock' \) | sort)"

if [ -n "$found" ]; then
    echo "FAIL: Rust/Cargo files remain in repository:" >&2
    echo "$found" >&2
    exit 1
fi

echo "PASS: zero-rust policy (0 *.rs, Cargo.toml, Cargo.lock)"
