#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The version is written in more places than a bump remembers, because
# most of them cannot inherit it from the root manifest: the two crates
# that sit outside the workspace (`viewport-shell-cef` and
# `viewport-shell-servo`, excluded so their engine-only dependency trees
# can carry lock files of their own); the two derivations in flake.nix,
# one per excluded crate; package.json and package-lock.json, whose two
# version fields npm writes independently; docs/viewport.1, which every
# package installs as the manual page; and the six AUR recipes under
# packaging/aur together with the `.SRCINFO` beside each of them — what
# the AUR actually serves and builds from — the release surface Arch
# users install from. Bump one and miss another and the mismatch ships:
# a package reporting a version no tag was cut from.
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
# excluded. The manual page's `.TH` line is tokenized the way roff
# quotes it, and its release field read for the version it names. The
# PKGBUILDs are parsed, never sourced (see aur_metadata: sourcing would
# run a recipe's code), and each `.SRCINFO` is held field by field to
# the recipe beside it — indentation, line order and a field that moved
# cannot hide a version, and a source line that lost its `#commit=` pin
# cannot pass. python3 (>= 3.11, for tomllib) does the parsing; it is
# present on every runner this gate runs on, and the gate names it when
# it is not.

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
    echo "check-versions: $name is ${found:-unset}, apps/artery/package.blood is $expected" >&2
    status=1
  fi
}

# blood_version <file> — extract `version: "..."` from a Blood package manifest.
blood_version() {
  python3 - "$1" <<'PY'
import re
import sys

path = sys.argv[1]
try:
    text = open(path, encoding="utf-8").read()
    m = re.search(r'(?m)^\s*version:\s*"([^"]+)"', text)
    print(m.group(1) if m else "")
except Exception as exc:
    print(f"check-versions: {path}: {exc}", file=sys.stderr)
    print()
PY
}

# flake_workspace_version — extract `workspaceVersion = "..."` from flake.nix.
flake_workspace_version() {
  python3 - <<'PY'
import re
text = open("flake.nix", encoding="utf-8").read()
m = re.search(r'(?m)^\s*workspaceVersion\s*=\s*"([^"]+)"', text)
print(m.group(1) if m else "")
PY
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

# man_version — the version docs/viewport.1's `.TH` line names in its
# release field (`"viewport 0.12.0"`, the fourth field and what `man`
# reports on the header line), or empty when it names none. Every
# PKGBUILD installs the page and `man viewport` shows it, so a bump that
# misses it ships a manual claiming the old release.
man_version() {
  python3 - <<'PY'
import re
import shlex

for line in open("docs/viewport.1", encoding="utf-8"):
    if not line.startswith(".TH"):
        continue
    try:
        fields = shlex.split(line)
    except ValueError:
        break
    for field in fields[2:]:
        release = re.match(r"viewport[ \t]+(v?\d+(?:\.\d+)+)", field)
        if release:
            print(release.group(1).lstrip("v"))
            raise SystemExit(0)
        bare = re.fullmatch(r"v?(\d+(?:\.\d+)+)", field)
        if bare:
            print(bare.group(1))
            raise SystemExit(0)
    break
print()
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

# aur_metadata <expected> <tag_commit> <recipe>... — the six AUR
# recipes under packaging/aur and the .SRCINFO beside each of them,
# read structurally and never executed. Prints `check-versions: ...` for
# every disagreement and exits 1 when there is one.
#
# Nothing is sourced. makepkg does source its recipe, but this gate runs
# in the checkout rather than in a build directory, and sourcing is the
# one thing here that would run a recipe's code: a top-level command
# would execute with this script's environment, and `_commit=$(...)`-
# shaped lines would run whatever they name. So both files are parsed as
# what they are — a recipe is top-level assignments (scalars, `(...)`
# arrays, `$name` references to values assigned above them, quoting
# honoured), and a `.SRCINFO` is `key = value` lines under a pkgbase
# section and a pkgname one. Function bodies are skipped outright: their
# heredocs and commands are not metadata, and `pkgver()` is a function
# here, not the `pkgver=` marker beside it.
aur_metadata() {
  python3 - "$@" <<'PY'
import re
import sys

expected, tag_commit = sys.argv[1], sys.argv[2]
recipes = sys.argv[3:]
source_recipes, git_recipes = recipes[:3], recipes[3:]
release_form = re.compile(re.escape(expected) + r"\.r\d+\.g[0-9a-f]+")

# The fields `makepkg --printsrcinfo` emits for these packages. The
# .SRCINFO may name others (a later makepkg grows the set) and they are
# compared too; this list is the other direction, so a field the recipe
# has and its published metadata dropped is still caught.
INFO_KEYS = [
    "pkgdesc", "pkgver", "pkgrel", "url", "arch", "license", "groups",
    "makedepends", "checkdepends", "depends", "optdepends", "provides",
    "conflicts", "replaces", "options", "backup", "noextract", "source",
    "validpgpkeys", "sha256sums",
]

problems = []


def problem(message):
    problems.append(message)


def render(values):
    return ", ".join(values) if values else "unset"


def substitute(text, assigned):
    def replace(match):
        name = match.group(1) or match.group(2)
        values = assigned.get(name) or [""]
        return values[0]

    return re.sub(
        r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)", replace, text
    )


def shell_words(text, assigned):
    """The words of a bash scalar or array body: quotes delimit, `#` at a
    word start runs to the end of the line, `$name` takes the value
    assigned above it."""
    out = []
    i, n = 0, len(text)
    while i < n:
        char = text[i]
        if char in " \t\n":
            i += 1
        elif char == "#":
            end = text.find("\n", i)
            i = n if end < 0 else end
        elif char in "'\"":
            quote = char
            i += 1
            word = []
            while i < n and text[i] != quote:
                if text[i] == "\\" and quote == '"':
                    i += 1
                    if i >= n:
                        break
                word.append(text[i])
                i += 1
            i += 1
            out.append(substitute("".join(word), assigned))
        else:
            word = []
            while i < n and text[i] not in " \t\n'\"#":
                word.append(text[i])
                i += 1
            out.append(substitute("".join(word), assigned))
    return out


def split_array(text):
    """The body of the `(...)` opening at text[0], and the offset just
    past the `)`, or (None, None) when it does not close in text."""
    depth = 0
    i, n = 0, len(text)
    while i < n:
        char = text[i]
        if char in "'\"":
            quote = char
            i += 1
            while i < n and text[i] != quote:
                if text[i] == "\\" and quote == '"':
                    i += 1
                i += 1
        elif char == "#":
            end = text.find("\n", i)
            i = n if end < 0 else end
            continue
        elif char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
            if depth == 0:
                return text[1:i], i + 1
        i += 1
    return None, None


def assignments(path):
    """name -> [value, ...] for the recipe's top-level assignments, in
    the order and arity `makepkg --printsrcinfo` prints them."""
    lines = open(path, encoding="utf-8").read().split("\n")
    found = {}
    i = 0
    inside_function = False
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        i += 1
        if inside_function:
            # A function ends at the `}` in the first column; every
            # recipe here writes it there, and its heredoc bodies
            # contain none.
            inside_function = stripped != "}"
            continue
        if re.match(r"^[A-Za-z_][A-Za-z0-9_]*\s*\(\)\s*\{?\s*$", stripped):
            inside_function = True
            continue
        if not stripped or stripped.startswith("#"):
            continue
        match = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$", stripped)
        if not match:
            continue
        name, rest = match.group(1), match.group(2)
        if rest.lstrip().startswith("("):
            body, _ = split_array(rest.lstrip())
            while body is None and i < len(lines):
                rest += "\n" + lines[i]
                i += 1
                body, _ = split_array(rest.lstrip())
            found[name] = shell_words(body or "", found)
        else:
            found[name] = shell_words(rest, found)[:1]
    return found


def srcinfo(path):
    """The .SRCINFO's sections as key -> [value, ...]: a blank line ends
    the pkgbase section and starts the package's."""
    sections = [{}]
    for line in open(path, encoding="utf-8").read().split("\n"):
        if not line.strip():
            sections.append({})
            continue
        key, separator, value = line.strip().partition(" = ")
        if separator:
            sections[-1].setdefault(key, []).append(value)
    return [section for section in sections if section]


def scalar(assigned, name):
    return (assigned.get(name) or [""])[0]


for recipe in source_recipes:
    recipe_path = f"packaging/aur/{recipe}/PKGBUILD"
    assigned = assignments(recipe_path)
    pkgver = scalar(assigned, "pkgver")
    commit = scalar(assigned, "_commit")
    tag = scalar(assigned, "_tag")

    tag_version = tag[1:] if tag.startswith("v") else tag
    if tag_version != expected:
        problem(f"{recipe_path} (_tag) is {tag or 'unset'}, Cargo.toml is {expected}")

    if pkgver == expected:
        # At a release `_commit` is the commit the tag points at. Where
        # the tag is present locally, hold it to that; a shallow CI
        # checkout without tags still gets every other check here.
        if tag_commit and commit != tag_commit:
            problem(
                f"{recipe_path} (_commit) is {commit or 'unset'}, "
                f"v{expected} points at {tag_commit}"
            )
    elif release_form.fullmatch(pkgver or ""):
        short = pkgver.rsplit(".g", 1)[1]
        if not commit.startswith(short):
            problem(
                f"{recipe_path} (_commit) is {commit or 'unset'}, "
                f"pkgver names commit {short}"
            )
    else:
        problem(
            f"{recipe_path} (pkgver) is {pkgver or 'unset'}, expected "
            f"{expected} or {expected}.r<N>.g<short> (Cargo.toml is {expected})"
        )

    if not commit:
        problem(f"{recipe_path} has no _commit")

aur_commit = ""
for recipe in source_recipes:
    recipe_path = f"packaging/aur/{recipe}/PKGBUILD"
    commit = scalar(assignments(recipe_path), "_commit")
    if not commit:
        continue
    if aur_commit and commit != aur_commit:
        problem(
            f"{recipe_path} (_commit) is {commit}, expected {aur_commit} "
            f"(the other source recipes)"
        )
    elif not aur_commit:
        aur_commit = commit

for recipe in git_recipes:
    recipe_path = f"packaging/aur/{recipe}/PKGBUILD"
    marker = scalar(assignments(recipe_path), "pkgver")
    if not release_form.fullmatch(marker or ""):
        problem(
            f"{recipe_path} (pkgver) is {marker or 'unset'}, expected "
            f"{expected}.r<N>.g<short> (Cargo.toml is {expected})"
        )

for recipe in recipes:
    base = f"packaging/aur/{recipe}"
    assigned = assignments(f"{base}/PKGBUILD")
    sections = srcinfo(f"{base}/.SRCINFO")
    info = sections[0] if sections else {}
    package = sections[1] if len(sections) > 1 else {}
    name = scalar(assigned, "pkgname")

    if scalar(info, "pkgbase") != name:
        problem(
            f"{base}/.SRCINFO (pkgbase) is {scalar(info, 'pkgbase') or 'unset'}, "
            f"PKGBUILD is {name or 'unset'}"
        )
    if scalar(package, "pkgname") != name:
        problem(
            f"{base}/.SRCINFO (pkgname) is {scalar(package, 'pkgname') or 'unset'}, "
            f"PKGBUILD is {name or 'unset'}"
        )

    # A source line pinning a tag is the failure this check exists for:
    # the tag can be moved under the package after it is published.
    tag_pinned = False
    for value in assigned.get("source", []) + info.get("source", []):
        if "#tag=" in value:
            tag_pinned = True
            problem(
                f"{base} pins a mutable tag ({value}); the source line must pin "
                f"#commit=<the commit the tag names>"
            )

    compared = set(INFO_KEYS) | (set(info) - {"pkgbase"})
    for key in sorted(compared):
        if key == "source" and tag_pinned:
            continue
        want = assigned.get(key, [])
        got = info.get(key, [])
        if want != got:
            problem(f"{base}/.SRCINFO ({key}) is {render(got)}, PKGBUILD says {render(want)}")

for message in problems:
    print(f"check-versions: {message}", file=sys.stderr)
sys.exit(1 if problems else 0)
PY
}

expected="$(blood_version apps/artery/package.blood)"
if [ -z "$expected" ]; then
  echo "check-versions: no version found in apps/artery/package.blood" >&2
  exit 1
fi

check_one "workspace.blood (exists)" "$([ -f workspace.blood ] && echo "$expected" || echo missing)"
check_one "flake.nix (workspaceVersion)" "$(flake_workspace_version)"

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

check_one "docs/viewport.1" "$(man_version)"

# The six AUR recipes and the .SRCINFO that publishes each of them. A
# source recipe pins the release three ways: `pkgver=` (what the package
# claims to be), `_tag=` (the tag it was cut from — dead documentation
# today, since the source line pins by `_commit`, but the one
# human-readable claim of which release this is), and `_commit=` (the
# immutable commit the tag points at). All three must agree with
# Cargo.toml and with each other, or a bump that reached Cargo.toml but
# not the recipes publishes an AUR package claiming a version no tag
# was cut from. Between releases a source recipe may instead carry the
# git-describe form `X.Y.Z.rN.gSHORT` (see "Cutting a release" in
# packaging/aur/README.md); then `_commit` must be the full form of the
# commit SHORT names.
#
# The `-git` twins follow `main` and their `pkgver=` line is a marker
# makepkg rewrites via `pkgver()` at build time, so only its release
# prefix — the part that names the tag it describes from — is checked;
# the `.rN.gSHORT` tail is whatever the last builder saw, by
# construction.
#
# The `.SRCINFO` beside each recipe is what the AUR serves and builds
# from, never the PKGBUILD in this repository, so it is held to the
# PKGBUILD field by field rather than merely scanned for a version: a
# recipe whose source line had moved to `#commit=` while its published
# metadata still advertised `#tag=` would install a mutable ref and pass
# every gate that read only the PKGBUILD.
tag_commit="$(git rev-parse -q --verify "refs/tags/v${expected}^{commit}" 2>/dev/null || true)"
if ! aur_metadata "$expected" "$tag_commit" \
  viewport-chromium viewport-webkitgtk viewport-wpe \
  viewport-chromium-git viewport-webkitgtk-git viewport-wpe-git; then
  status=1
fi

exit "$status"
