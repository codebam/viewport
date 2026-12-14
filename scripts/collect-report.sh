#!/usr/bin/env bash
#
# Collect one file describing what happened, for reporting a problem.
#
# A log on its own rarely settles anything: the same line means different things
# on different hardware, with a different renderer, or against a different
# build. This gathers the log together with the facts needed to read it — which
# commit, which wlroots, which GPU, what the config actually said — into a
# single file to hand over.
#
#   ./scripts/collect-report.sh              # newest log it can find
#   ./scripts/collect-report.sh path/to.log  # a particular one
#
# Nothing is uploaded anywhere. The result is a plain file; read it before
# sending it on. It is written mode 0600, and secret values in the config
# (everything under "env", and password/token-style keys) are redacted, so
# the report is safe to share without handing over credentials.
set -euo pipefail
umask 077

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
out=${VIEWPORT_REPORT:-$HOME/viewport-report-$(date +%Y%m%d-%H%M%S).txt}

# Where a log might be, newest first: the container runs, then start.sh's, then
# the rotated copy start.sh keeps of the run before this one.
find_log() {
	if [ $# -gt 0 ]; then
		printf '%s\n' "$1"
		return
	fi
	local candidates=()
	[ -d "${VIEWPORT_LOGDIR:-$HOME/viewport-logs}" ] &&
		while IFS= read -r line; do candidates+=("$line"); done < <(
			find "${VIEWPORT_LOGDIR:-$HOME/viewport-logs}" -name '*.log' \
				-printf '%T@ %p\n' 2>/dev/null | sort -rn | cut -d' ' -f2-
		)
	[ -f "$HOME/viewport.log" ] && candidates+=("$HOME/viewport.log")
	[ -f "$HOME/viewport.log.1" ] && candidates+=("$HOME/viewport.log.1")
	[ ${#candidates[@]} -gt 0 ] && printf '%s\n' "${candidates[0]}"
}

log=$(find_log "$@" || true)

section() { printf '\n===== %s =====\n' "$1"; }

# Print a config with secret values replaced by <redacted>: every value under
# an "env" key (kept by name, since which variables are set matters and what
# they are set to may be a token), and the value under any password/token/
# secret-style key at any depth. A config is hand-written JSONC, so comments
# and trailing commas are stripped string-safely before parsing; a name like
# "token_env" (the name of a variable, not a credential) is left alone. When
# python3 is unavailable or cannot parse the file, fall back to line-wise
# redaction of the same keys rather than dumping the raw file.
redact_config() {
	local file=$1
	if command -v python3 >/dev/null 2>&1; then
		python3 - "$file" <<'PY' && return 0
import json
import sys


def strip_comments(text):
    out, i, n, in_str, esc = [], 0, len(text), False, False
    while i < n:
        c = text[i]
        if in_str:
            out.append(c)
            if esc:
                esc = False
            elif c == "\\":
                esc = True
            elif c == '"':
                in_str = False
            i += 1
            continue
        if c == '"':
            in_str, esc = True, False
            out.append(c)
            i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "*":
            i += 2
            while i + 1 < n and not (text[i] == "*" and text[i + 1] == "/"):
                if text[i] == "\n":
                    out.append("\n")
                i += 1
            i += 2
            continue
        out.append(c)
        i += 1
    return "".join(out)


def strip_trailing_commas(text):
    out, i, n, in_str, esc = [], 0, len(text), False, False
    while i < n:
        c = text[i]
        if in_str:
            out.append(c)
            if esc:
                esc = False
            elif c == "\\":
                esc = True
            elif c == '"':
                in_str = False
            i += 1
            continue
        if c == '"':
            in_str, esc = True, False
            out.append(c)
            i += 1
            continue
        if c == ",":
            j = i + 1
            while j < n and text[j] in " \t\r\n":
                j += 1
            if j < n and text[j] in "}]":
                i += 1
                continue
        out.append(c)
        i += 1
    return "".join(out)


SECRET_KEYS = {
    "password", "passwd", "passphrase", "secret", "token", "api_key",
    "apikey", "api-key", "access_token", "auth_token", "credential",
    "credentials", "private_key", "authorization",
}
SECRET_SUFFIXES = (
    "_password", "_passwd", "_passphrase", "_secret", "_token",
    "_api_key", "_apikey", "_credential", "_credentials", "_private_key",
)


def is_secret_key(key):
    k = key.lower()
    return k in SECRET_KEYS or k.endswith(SECRET_SUFFIXES)


def walk(value):
    if isinstance(value, dict):
        out = {}
        for k, val in value.items():
            if k.lower() == "env" and isinstance(val, dict):
                out[k] = {ek: "<redacted>" for ek in val}
            elif k.lower() == "env" and isinstance(val, list):
                out[k] = [
                    (item.split("=", 1)[0] + "=<redacted>"
                     if isinstance(item, str) and "=" in item else "<redacted>")
                    for item in val
                ]
            elif is_secret_key(k):
                out[k] = "<redacted>"
            else:
                out[k] = walk(val)
        return out
    if isinstance(value, list):
        return [walk(item) for item in value]
    return value


try:
    with open(sys.argv[1], encoding="utf-8", errors="replace") as f:
        text = f.read()
    data = json.loads(strip_trailing_commas(strip_comments(text)))
except Exception:
    sys.exit(1)
sys.stdout.write(json.dumps(walk(data), indent=2, ensure_ascii=False) + "\n")
PY
		printf '[config is not parseable JSON/JSONC; shown with values redacted line-wise]\n'
	fi
	awk '
function brace_delta(s,   opens, closes) {
	opens = gsub(/\{/, "{", s)
	closes = gsub(/\}/, "}", s)
	return opens - closes
}
function bracket_delta(s,   opens, closes) {
	opens = gsub(/\[/, "[", s)
	closes = gsub(/\]/, "]", s)
	return opens - closes
}
function redact_pairs(line,   out, start, len, seg) {
	out = ""
	while (match(line, /"[^"]*"[[:space:]]*:[[:space:]]*("[^"]*"|[^,}[:space:]][^,}]*)/)) {
		start = RSTART
		len = RLENGTH
		seg = substr(line, start, len)
		sub(/:[[:space:]]*.*$/, ": \"<redacted>\"", seg)
		out = out substr(line, 1, start - 1) seg
		line = substr(line, start + len)
	}
	return out line
}
function redact_secrets(line,   out, start, len, seg) {
	out = ""
	# Case-insensitive via bracket classes (portable awk has no IGNORECASE).
	while (match(line, /"[^"]*([Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Aa][Ss][Ss][Pp][Hh][Rr][Aa][Ss][Ee]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Tt][Oo][Kk][Ee][Nn]|[Aa][Pp][Ii][-_]?[Kk][Ee][Yy]|[Cc][Rr][Ee][Dd][Ee][Nn][Tt][Ii][Aa][Ll]|[Pp][Rr][Ii][Vv][Aa][Tt][Ee][_-][Kk][Ee][Yy])[^"]*"[[:space:]]*:[[:space:]]*("[^"]*"|[^,}[:space:]][^,}]*)/)) {
		start = RSTART
		len = RLENGTH
		seg = substr(line, start, len)
		sub(/:[[:space:]]*.*$/, ": \"<redacted>\"", seg)
		out = out substr(line, 1, start - 1) seg
		line = substr(line, start + len)
	}
	return out line
}
function redact_list(line,   out, start, len, seg) {
	out = ""
	while (match(line, /"[^"]*=[^"]*"/)) {
		start = RSTART
		len = RLENGTH
		seg = substr(line, start, len)
		sub(/=.*"$/, "=<redacted>\"", seg)
		out = out substr(line, 1, start - 1) seg
		line = substr(line, start + len)
	}
	return out line
}
BEGIN { in_env = 0; want_open = 0; is_list = 0; depth = 0 }
{
	line = $0
	if (want_open) {
		want_open = 0
		brace = index(line, "{")
		bracket = index(line, "[")
		if (bracket > 0 && (brace == 0 || bracket < brace)) {
			is_list = 1
		}
		delta = is_list ? bracket_delta(line) : brace_delta(line)
		if (delta > 0) {
			in_env = 1
			depth = delta
		}
		print is_list ? redact_list(line) : (in_env ? redact_pairs(line) : redact_secrets(line))
		next
	}
	if (in_env) {
		depth += is_list ? bracket_delta(line) : brace_delta(line)
		if (depth <= 0) {
			in_env = 0
			depth = 0
		}
		print is_list ? redact_list(line) : redact_pairs(line)
		next
	}
	if (match(line, /"env"[[:space:]]*:/)) {
		start = RSTART
		len = RLENGTH
		rest = substr(line, start + len)
		brace = index(rest, "{")
		bracket = index(rest, "[")
		is_list = (bracket > 0 && (brace == 0 || bracket < brace))
		openpos = is_list ? bracket : brace
		if (openpos > 0) {
			prefix = substr(line, 1, start + len + openpos - 1)
			tail = substr(line, start + len + openpos)
			delta = is_list ? bracket_delta(line) : brace_delta(line)
			was_list = is_list
			if (delta > 0) {
				in_env = 1
				depth = delta
			} else {
				is_list = 0
			}
			print prefix (was_list ? redact_list(tail) : redact_pairs(tail))
			next
		}
		want_open = 1
	}
	print redact_secrets(line)
}
' "$file"
}

# Create/truncate the report privately before any contents are written:
# umask 077 covers a new file, and chmod covers one that already exists
# with looser permissions (VIEWPORT_REPORT may point at an old report).
: > "$out"
chmod 600 "$out" 2>/dev/null || true

{
	printf 'viewport report, %s\n' "$(date -Is)"

	section "version"
	if git -C "$repo" rev-parse --git-dir >/dev/null 2>&1; then
		printf 'commit:  %s\n' "$(git -C "$repo" describe --always --dirty)"
		printf 'subject: %s\n' "$(git -C "$repo" log -1 --pretty=%s)"
	fi
	# The installed copy may be a different build from the checkout, and which
	# one was running is usually the first thing worth knowing. Cargo puts
	# binaries under target/ (release before debug) — there is no build/
	# tree any more — and an explicit CARGO_TARGET_DIR may point at a
	# shared target directory outside this checkout.
	command -v viewport >/dev/null && printf 'installed: %s\n' "$(command -v viewport)"
	candidates=()
	case ${CARGO_TARGET_DIR:-} in
		/*) candidates+=("$CARGO_TARGET_DIR/release/viewport" \
			"$CARGO_TARGET_DIR/debug/viewport") ;;
	esac
	[ "${CARGO_TARGET_DIR:-}" = "$repo/target" ] ||
		candidates+=("$repo/target/release/viewport" \
			"$repo/target/debug/viewport")
	for candidate in "${candidates[@]}"; do
		[ -x "$candidate" ] || continue
		printf 'checkout build: %s (%s)\n' "$candidate" \
			"$(date -r "$candidate" -Is 2>/dev/null || true)"
	done

	section "system"
	printf 'kernel:  %s\n' "$(uname -sr)"
	if [ -r /etc/os-release ]; then
		distro=$(sed -n 's/^PRETTY_NAME=//p' /etc/os-release | head -1)
		distro=${distro%\"}; distro=${distro#\"}
		distro=${distro%\'}; distro=${distro#\'}
		printf 'distro:  %s\n' "${distro:-unknown}"
	fi
	printf 'session: %s\n' "${XDG_SESSION_TYPE:-none} (WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-unset})"

	section "graphics"
	for card in /sys/class/drm/card*/device/driver; do
		[ -e "$card" ] || continue
		printf 'driver:  %s\n' "$(basename "$(readlink -f "$card")")"
		break
	done
	for connector in /sys/class/drm/*-*/status; do
		[ -r "$connector" ] || continue
		name=$(basename "$(dirname "$connector")")
		printf 'output:  %-24s %s\n' "$name" "$(cat "$connector")"
	done

	section "config"
	config=${XDG_CONFIG_HOME:-$HOME/.config}/viewport/config.json
	if [ -r "$config" ]; then
		printf 'from %s (secret values redacted)\n' "$config"
		redact_config "$config"
	else
		printf 'no config file; built-in defaults are in use\n'
	fi

	section "log"
	# Which log this is matters as much as its contents: a container run and a
	# start.sh run fail in different ways, and picking the wrong one has already
	# sent a report describing the wrong session.
	if [ -n "$log" ] && [ -r "$log" ]; then
		case $log in
			*viewport-logs/*) printf 'source: the container script\n' ;;
			*viewport.log.1) printf 'source: start.sh, the run before the last one\n' ;;
			*viewport.log)   printf 'source: start.sh\n' ;;
		esac
		printf 'from %s (%s lines)\n\n' "$log" "$(wc -l < "$log")"
		# The whole thing when it is small, otherwise the ends: a failure shows
		# up either where it started or where everything stopped, and the middle
		# of a long run is mostly frame timing.
		if [ "$(wc -l < "$log")" -le 400 ]; then
			cat "$log"
		else
			head -120 "$log"
			printf '\n... [middle omitted] ...\n\n'
			tail -260 "$log"
		fi
	else
		printf 'no log found. start.sh writes ~/viewport.log; the container\n'
		printf 'script writes into ~/viewport-logs. Pass a path to use another.\n'
	fi
} > "$out" 2>&1
chmod 600 "$out" 2>/dev/null || true

echo "wrote $out"
printf 'log used: %s\n' "${log:-none}"
echo
echo "It is a plain text file (mode 600) — read it before sending it on. It"
echo "contains your config with secret/env values redacted, your output names"
echo "and the compositor log, and nothing else."
