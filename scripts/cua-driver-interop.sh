#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
#
# One-command repro: cua-driver 0.52.0 against a --headless Viewport.
#
# Starts a private headless Viewport, a session D-Bus, an AT-SPI bus, a GTK4
# fixture window (with a scroll area and a slider so every gesture is observable
# in its stdout), and the cua-driver daemon with its native-Wayland backend
# enabled. It then walks every capability rung, writes each raw driver reply to
# the output directory, and prints a PASS / EXPECTED GAP / FAIL matrix.
#
# Run from a fresh shell (the script re-execs itself in `nix develop .#rust`):
#
#   scripts/cua-driver-interop.sh
#   CUA_INTEROP_OUT=/tmp/cua-out scripts/cua-driver-interop.sh
#
# Env overrides:
#   VIEWPORT_BIN   use an existing viewport binary instead of building one
#   CUA_DRIVER_BIN use an existing cua-driver 0.52.0 binary
#   CUA_INTEROP_OUT directory for raw replies, screenshots and logs
set -uo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
if [ -z "${VIEWPORT_CUA_IN_DEV_SHELL:-}" ] \
  && { ! command -v cargo >/dev/null 2>&1 || ! pkg-config --exists gtk4 2>/dev/null; }; then
  export VIEWPORT_CUA_IN_DEV_SHELL=1
  cd "$REPO" || exit 1
  exec nix develop .#rust --command bash "$REPO/scripts/cua-driver-interop.sh" "$@"
fi

CUA_VERSION=0.52.0
CUA_TARBALL_URL="https://github.com/trycua/cua/releases/download/cua-driver-rs-v${CUA_VERSION}/cua-driver-rs-${CUA_VERSION}-linux-x86_64-binary.tar.gz"
CUA_TARBALL_SHA256=55c99ec4177170b1a440a5efd41e55bacae1e9fe257c96dcd9e5b81ef9085036
CUA_BIN_SHA256=2809161490351e7ba6b870a0bc2528e713927e98ae1dd54557aa0cdf9b454193
CUA_DIR=${CUA_DRIVER_DIR:-$HOME/.cache/cua-driver-${CUA_VERSION}}
CUA=${CUA_DRIVER_BIN:-$CUA_DIR/cua-driver}
CUA_TARBALL=$CUA_DIR/cua-driver-rs-${CUA_VERSION}-linux-x86_64-binary.tar.gz

OUT=${CUA_INTEROP_OUT:-$(mktemp -d /tmp/cua-interop.XXXXXX)}
LOGS=$OUT/logs
mkdir -p "$LOGS"
RUNTIME=$(mktemp -d /tmp/vpcua.XXXXXX)
chmod 700 "$RUNTIME"
PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done
  wait 2>/dev/null
  rm -rf "$RUNTIME"
}
trap cleanup EXIT

fail() { echo "cua-driver-interop: $*" >&2; exit 2; }

# ── cua-driver 0.52.0 (pinned, checksum-verified) ────────────────────────────
if [ ! -x "$CUA" ]; then
  mkdir -p "$CUA_DIR"
  if [ ! -f "$CUA_TARBALL" ]; then
    echo "fetching cua-driver ${CUA_VERSION} from GitHub..."
    curl -fsSL -o "$CUA_TARBALL" "$CUA_TARBALL_URL" || fail "could not download $CUA_TARBALL_URL"
  fi
  echo "${CUA_TARBALL_SHA256}  ${CUA_TARBALL}" | sha256sum -c - >/dev/null \
    || fail "cua-driver tarball sha256 mismatch: $CUA_TARBALL"
  tar xzf "$CUA_TARBALL" -C "$CUA_DIR" "cua-driver" || fail "could not extract cua-driver"
fi
echo "${CUA_BIN_SHA256}  ${CUA}" | sha256sum -c - >/dev/null \
  || fail "cua-driver binary sha256 mismatch (expected ${CUA_VERSION}): $CUA"
ACTUAL_VERSION=$("$CUA" --version 2>/dev/null | head -1)
[ "$ACTUAL_VERSION" = "cua-driver ${CUA_VERSION}" ] \
  || fail "unexpected cua-driver version: '${ACTUAL_VERSION}'"

# ── helpers from nixpkgs (already in the store on nixos-server) ──────────────
ATSPI=$(nix build --no-link --print-out-paths nixpkgs#at-spi2-core 2>/dev/null | tail -1)
WTYPE_DIR=$(nix build --no-link --print-out-paths nixpkgs#wtype 2>/dev/null | tail -1)
[ -x "$ATSPI/libexec/at-spi-bus-launcher" ] || fail "at-spi2-core not found (nixpkgs#at-spi2-core)"
[ -x "$WTYPE_DIR/bin/wtype" ] || fail "wtype not found (nixpkgs#wtype)"

# ── viewport binary from this checkout ───────────────────────────────────────
if [ -n "${VIEWPORT_BIN:-}" ]; then
  [ -x "$VIEWPORT_BIN" ] || fail "VIEWPORT_BIN is not executable: $VIEWPORT_BIN"
  cp "$VIEWPORT_BIN" "$OUT/viewport"
else
  # Never create a per-worktree target/ directory. Prefer the shared target
  # already exported by the agent environment, else the main checkout's target.
  if [ -z "${CARGO_TARGET_DIR:-}" ]; then
    GIT_COMMON=$(git -C "$REPO" rev-parse --git-common-dir 2>/dev/null || true)
    case "$GIT_COMMON" in
      */.git) CARGO_TARGET_DIR=$(cd "$(dirname "$GIT_COMMON")" && pwd)/target ;;
      *) CARGO_TARGET_DIR=$REPO/target ;;
    esac
    export CARGO_TARGET_DIR
  fi
  TARGET_DIR=$CARGO_TARGET_DIR
  BUILT=$TARGET_DIR/debug/viewport
  # The shared CARGO_TARGET_DIR can hold a crate compiled from another
  # worktree that happens to share the same package hash. Rebuild (touching
  # the sources so cargo cannot reuse that crate) unless the binary provably
  # carries the virtual-pointer handler this branch is about.
  if [ ! -x "$BUILT" ] || ! grep -aq 'virtual pointer: event refused while locked' "$BUILT"; then
    echo "building viewport from $REPO..."
    touch "$REPO/crates/viewport-ipc/src/lib.rs" \
          "$REPO/crates/viewport-ipc/src/request.rs" \
          "$REPO/crates/viewport-ipc/src/event.rs" \
          "$REPO/crates/viewport/src/state.rs" \
          "$REPO/crates/viewport/src/input.rs" \
          "$REPO/crates/viewport/src/handlers/mod.rs" \
          "$REPO/crates/viewport/src/apply.rs" \
          "$REPO/crates/viewport/src/views.rs"
    (cd "$REPO" && TMPDIR=/tmp cargo build -p viewport --bin viewport) >"$LOGS/build.log" 2>&1 \
      || { cat "$LOGS/build.log" >&2; fail "cargo build -p viewport --bin viewport failed"; }
  fi
  grep -aq 'virtual pointer: event refused while locked' "$BUILT" \
    || fail "built viewport does not contain the virtual-pointer handler (shared-target collision?)"
  cp "$BUILT" "$OUT/viewport"
fi
VIEWPORT=$OUT/viewport
chmod +x "$VIEWPORT"

# ── GTK4 fixture, compiled into the output directory ─────────────────────────
cat > "$OUT/gtk4-cua-test.c" <<'CEOF'
/* SPDX-License-Identifier: MIT */
#include <gtk/gtk.h>
#include <stdio.h>

static int clicks = 0;
static GtkWidget *status_label;
static GtkWidget *g_button;
static GtkWidget *g_entry;
static GtkWidget *g_scroll;
static GtkWidget *g_scale;

static gboolean print_bounds(gpointer data)
{
	GtkWidget *window = GTK_WIDGET(data);
	int ww = gtk_widget_get_width(window);
	int wh = gtk_widget_get_height(window);
	g_print("WINDOW_BOUNDS %d %d\n", ww, wh);
	struct {
		const char *name;
		GtkWidget *widget;
	} widgets[] = {
		{ "button", g_button },
		{ "entry", g_entry },
		{ "scroll", g_scroll },
		{ "scale", g_scale },
	};
	for (size_t i = 0; i < G_N_ELEMENTS(widgets); i++) {
		graphene_rect_t rect;
		if (gtk_widget_compute_bounds(widgets[i].widget, window, &rect)) {
			g_print("BOUNDS %s %.0f %.0f %.0f %.0f\n", widgets[i].name,
				rect.origin.x, rect.origin.y, rect.size.width,
				rect.size.height);
		}
	}
	fflush(stdout);
	return G_SOURCE_REMOVE;
}

static void on_click(GtkButton *button, gpointer data)
{
	(void)button;
	(void)data;
	clicks++;
	char buf[64];
	snprintf(buf, sizeof buf, "clicked %d", clicks);
	gtk_label_set_text(GTK_LABEL(status_label), buf);
	g_print("BUTTON_CLICKED %d\n", clicks);
	fflush(stdout);
}

static void on_changed(GtkEditable *editable, gpointer data)
{
	(void)data;
	g_print("ENTRY_CHANGED %s\n", gtk_editable_get_text(editable));
	fflush(stdout);
}

static void on_scroll(GtkAdjustment *adj, gpointer data)
{
	(void)data;
	g_print("SCROLL_CHANGED %.1f\n", gtk_adjustment_get_value(adj));
	fflush(stdout);
}

static void on_entry_activate(GtkEntry *entry, gpointer data)
{
	(void)data;
	g_print("ENTRY_ACTIVATED %s\n", gtk_editable_get_text(GTK_EDITABLE(entry)));
	fflush(stdout);
}

static void draw_red(GtkDrawingArea *area, cairo_t *cr, int width, int height,
		     gpointer data)
{
	(void)area;
	(void)width;
	(void)height;
	(void)data;
	cairo_set_source_rgb(cr, 1.0, 0.0, 0.0);
	cairo_paint(cr);
}

static void on_scale(GtkRange *range, gpointer data)
{
	(void)data;
	g_print("SLIDER_CHANGED %.1f\n", gtk_range_get_value(range));
	fflush(stdout);
}

static void on_map(GtkWidget *widget, gpointer data)
{
	(void)data;
	g_timeout_add(500, print_bounds, widget);
}

static void on_activate(GtkApplication *app, gpointer data)
{
	(void)data;
	const char *title = g_getenv("CUA_TEST_TITLE");
	if (g_getenv("CUA_TEST_OCCLUDER") != NULL) {
		GtkWidget *occluder = gtk_application_window_new(app);
		gtk_window_set_title(GTK_WINDOW(occluder),
				     title ? title : "Occluder Window");
		gtk_window_set_default_size(GTK_WINDOW(occluder), 1280, 720);
		GtkWidget *area = gtk_drawing_area_new();
		gtk_widget_set_hexpand(area, TRUE);
		gtk_widget_set_vexpand(area, TRUE);
		gtk_drawing_area_set_draw_func(GTK_DRAWING_AREA(area), draw_red,
					       NULL, NULL);
		gtk_window_set_child(GTK_WINDOW(occluder), area);
		gtk_window_present(GTK_WINDOW(occluder));
		return;
	}
	GtkWidget *window = gtk_application_window_new(app);
	gtk_window_set_title(GTK_WINDOW(window), title ? title : "Viewport CUA Test");
	gtk_window_set_default_size(GTK_WINDOW(window), 480, 460);

	GtkWidget *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 8);
	gtk_widget_set_margin_top(box, 16);
	gtk_widget_set_margin_bottom(box, 16);
	gtk_widget_set_margin_start(box, 16);
	gtk_widget_set_margin_end(box, 16);

	GtkWidget *heading = gtk_label_new("Viewport CUA interop fixture");
	gtk_widget_set_halign(heading, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), heading);

	GtkWidget *button = gtk_button_new_with_label("Activate Target");
	gtk_widget_set_halign(button, GTK_ALIGN_START);
	g_signal_connect(button, "clicked", G_CALLBACK(on_click), NULL);
	gtk_box_append(GTK_BOX(box), button);
	g_button = button;

	GtkWidget *entry_label = gtk_label_new("Value Field");
	gtk_widget_set_halign(entry_label, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), entry_label);

	GtkWidget *entry = gtk_entry_new();
	gtk_editable_set_text(GTK_EDITABLE(entry), "seed");
	gtk_accessible_update_property(GTK_ACCESSIBLE(entry),
				       GTK_ACCESSIBLE_PROPERTY_LABEL, "Value Field", -1);
	g_signal_connect(entry, "changed", G_CALLBACK(on_changed), NULL);
	g_signal_connect(entry, "activate", G_CALLBACK(on_entry_activate), NULL);
	gtk_box_append(GTK_BOX(box), entry);
	g_entry = entry;

	GtkWidget *scroll = gtk_scrolled_window_new();
	gtk_accessible_update_property(GTK_ACCESSIBLE(scroll),
				       GTK_ACCESSIBLE_PROPERTY_LABEL, "Scroll Area", -1);
	gtk_widget_set_size_request(scroll, 320, 110);
	gtk_scrolled_window_set_policy(GTK_SCROLLED_WINDOW(scroll),
				       GTK_POLICY_NEVER, GTK_POLICY_AUTOMATIC);
	GtkWidget *grid = gtk_grid_new();
	gtk_grid_set_row_spacing(GTK_GRID(grid), 4);
	for (int i = 0; i < 40; i++) {
		char row[64];
		snprintf(row, sizeof row, "Row %02d - scrollable content", i);
		GtkWidget *label = gtk_label_new(row);
		gtk_widget_set_halign(label, GTK_ALIGN_START);
		gtk_grid_attach(GTK_GRID(grid), label, 0, i, 1, 1);
	}
	gtk_scrolled_window_set_child(GTK_SCROLLED_WINDOW(scroll), grid);
	g_scroll = scroll;
	GtkAdjustment *vadj =
		gtk_scrolled_window_get_vadjustment(GTK_SCROLLED_WINDOW(scroll));
	g_signal_connect(vadj, "value-changed", G_CALLBACK(on_scroll), NULL);
	gtk_box_append(GTK_BOX(box), scroll);

	GtkWidget *scale_label = gtk_label_new("Drag Target");
	gtk_widget_set_halign(scale_label, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), scale_label);

	GtkWidget *scale = gtk_scale_new_with_range(GTK_ORIENTATION_HORIZONTAL,
						    0.0, 100.0, 1.0);
	gtk_accessible_update_property(GTK_ACCESSIBLE(scale),
				       GTK_ACCESSIBLE_PROPERTY_LABEL, "Drag Target", -1);
	gtk_scale_set_draw_value(GTK_SCALE(scale), TRUE);
	gtk_range_set_value(GTK_RANGE(scale), 10.0);
	gtk_widget_set_size_request(scale, 400, 48);
	gtk_widget_set_halign(scale, GTK_ALIGN_START);
	g_signal_connect(scale, "value-changed", G_CALLBACK(on_scale), NULL);
	gtk_box_append(GTK_BOX(box), scale);
	g_scale = scale;

	status_label = gtk_label_new("idle");
	gtk_widget_set_halign(status_label, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), status_label);

	gtk_window_set_child(GTK_WINDOW(window), box);
	g_signal_connect(window, "map", G_CALLBACK(on_map), NULL);
	gtk_window_present(GTK_WINDOW(window));
}

int main(int argc, char **argv)
{
	const char *app_id = g_getenv("CUA_TEST_APP_ID");
	GtkApplication *app =
		gtk_application_new(app_id ? app_id : "org.viewport.CuaTest",
				    G_APPLICATION_DEFAULT_FLAGS);
	g_signal_connect(app, "activate", G_CALLBACK(on_activate), NULL);
	int status = g_application_run(G_APPLICATION(app), argc, argv);
	g_object_unref(app);
	return status;
}
CEOF
cc -std=c11 -Wall -Wextra $(pkg-config --cflags gtk4) \
  -o "$OUT/gtk4-cua-test" "$OUT/gtk4-cua-test.c" $(pkg-config --libs gtk4) \
  || fail "could not compile the GTK4 fixture"
GTK_FIXTURE=$OUT/gtk4-cua-test

# ── private session: D-Bus, AT-SPI bus, headless Viewport, client ────────────
cd "$OUT" || exit 1
unset WAYLAND_DISPLAY DISPLAY
export XDG_RUNTIME_DIR="$RUNTIME"
export XDG_DATA_DIRS="$ATSPI/share:${XDG_DATA_DIRS:-}"
# In a systemd user session at-spi-bus-launcher picks dbus-broker, whose
# activation of org.a11y.atspi.Registry fails ("unit failed"); force the
# dbus-daemon path its own accessibility.conf was written for.
export ATSPI_DBUS_IMPLEMENTATION=dbus-daemon
export PATH="$WTYPE_DIR/bin:$PATH"
for p in $(nix build --no-link --print-out-paths nixpkgs#libx11 nixpkgs#libxi 2>/dev/null); do
  if [ -f "$p/lib/libX11.so.6" ] || [ -f "$p/lib/libXi.so.6" ]; then
    export LD_LIBRARY_PATH="$p/lib:${LD_LIBRARY_PATH:-}"
  fi
done

mapfile -t DBUS_LINES < <(dbus-daemon --session --fork --print-address=1 --print-pid=1)
export DBUS_SESSION_BUS_ADDRESS="${DBUS_LINES[0]}"
PIDS+=("${DBUS_LINES[1]}")
[ -n "$DBUS_SESSION_BUS_ADDRESS" ] || fail "could not start a private session bus"

"$ATSPI/libexec/at-spi-bus-launcher" --launch-immediately >"$LOGS/atspi.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 50); do
  busctl --address="$DBUS_SESSION_BUS_ADDRESS" --no-pager list 2>/dev/null \
    | grep -q 'org\.a11y\.Bus' && break
  sleep 0.1
done

VIEWPORT_LOG=debug "$VIEWPORT" --headless --width 1280 --height 720 \
  >"$LOGS/viewport.log" 2>&1 &
VPID=$!
PIDS+=($VPID)
WAYLAND_DISPLAY=
for _ in $(seq 120); do
  WAYLAND_DISPLAY=$(grep -ao 'WAYLAND_DISPLAY=[A-Za-z0-9_-]*' "$LOGS/viewport.log" | head -1 | cut -d= -f2 || true)
  [ -n "$WAYLAND_DISPLAY" ] && break
  kill -0 "$VPID" 2>/dev/null || break
  sleep 0.1
done
[ -n "$WAYLAND_DISPLAY" ] || { tail -30 "$LOGS/viewport.log" >&2; fail "headless viewport did not publish a Wayland socket"; }
export WAYLAND_DISPLAY
SOCK="$RUNTIME/viewport-$WAYLAND_DISPLAY.sock"
for _ in $(seq 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
[ -S "$SOCK" ] || fail "viewport control socket missing: $SOCK"

GDK_BACKEND=wayland GTK_A11Y=atspi CUA_TEST_TITLE="Viewport CUA Test" \
  "$GTK_FIXTURE" >"$LOGS/gtk.log" 2>&1 &
PIDS+=($!)
sleep 1.2

view_query() { "$VIEWPORT" msg --socket "$SOCK" -t view.query --json >"$1" 2>/dev/null || true; }
view_id_by_title() {
  python3 - "$1" "$2" <<'PY'
import json,sys
try: d=json.load(open(sys.argv[1]))
except Exception: sys.exit(0)
for e in d.get('events',[]):
    if e.get('type')=='view.added' and sys.argv[2] in (e.get('title') or ''):
        print(e.get('id')); break
PY
}
TARGET_ID=
for _ in $(seq 60); do
  view_query "$OUT/view_query.json"
  TARGET_ID=$(view_id_by_title "$OUT/view_query.json" "Viewport CUA Test")
  [ -n "$TARGET_ID" ] && break
  sleep 0.1
done
[ -n "$TARGET_ID" ] || fail "GTK fixture window never appeared on the control socket"
WIN_X=40; WIN_Y=40; WIN_W=480; WIN_H=460
"$VIEWPORT" msg --socket "$SOCK" -t view.layout --id "$TARGET_ID" \
  --x "$WIN_X" --y "$WIN_Y" --width "$WIN_W" --height "$WIN_H" >/dev/null 2>&1
sleep 0.6

export CUA_DRIVER_RS_ENABLE_WAYLAND=1 CUA_TELEMETRY=0 DO_NOT_TRACK=1
CUA_SOCK="$RUNTIME/cua.sock"
"$CUA" serve --socket "$CUA_SOCK" --no-overlay >"$LOGS/cua.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 80); do [ -S "$CUA_SOCK" ] && break; sleep 0.1; done
[ -S "$CUA_SOCK" ] || { cat "$LOGS/cua.log" >&2; fail "cua-driver daemon did not create $CUA_SOCK"; }
sleep 0.3

# Every call carries one session label: snapshots/element_tokens live in that
# session across the CLI's one-shot connections.
cua_call() {
  local tool=$1 json=$2 out=$3
  printf '%s' "$json" | timeout 60 "$CUA" call --socket "$CUA_SOCK" "$tool" >"$out" 2>"$out.err"
  local rc=$?
  echo "[$tool rc=$rc]"
  return 0
}

# ── rung 1: capability probe ─────────────────────────────────────────────────
echo "=== rung 1: capability probe ==="
cua_call health_report '{}' "$OUT/health_report.json"
cua_call list_windows '{}' "$OUT/list_windows.json"
WINDOW_LINE=$(python3 - "$OUT/list_windows.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
for w in d.get('windows',[]):
    if 'Viewport CUA Test' in w.get('title',''):
        print(w.get('window_id'), w.get('pid')); break
PY
)
WID=$(echo "$WINDOW_LINE" | awk '{print $1}')
WPID=$(echo "$WINDOW_LINE" | awk '{print $2}')
[ -n "${WID:-}" ] && [ -n "${WPID:-}" ] || { cat "$OUT/list_windows.json" >&2; fail "list_windows did not find the GTK fixture"; }

# ── rung 2: desktop capture (screencopy tier) and per-toplevel capture ───────
echo "=== rung 2: capture ==="
cua_call get_desktop_state "{\"session\":\"cua-probe\",\"screenshot_out_file\":\"$OUT/desktop.png\"}" "$OUT/desktop.json"
cua_call get_window_state "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"tree_format\":\"elements\"}" "$OUT/window_state.json"
python3 - "$OUT/desktop.png" "$OUT/desktop_occluded.png" > "$OUT/pixels.txt" <<'PY'
import struct,zlib,sys
def decode(path):
    data=open(path,'rb').read()
    w,h,bd,ct,comp,filt,inter=struct.unpack('>IIBBBBB', data[16:29])
    pos=8; idat=b''
    while pos<len(data):
        ln=struct.unpack('>I',data[pos:pos+4])[0]; typ=data[pos+4:pos+8]; body=data[pos+8:pos+8+ln]
        if typ==b'IDAT': idat+=body
        pos+=12+ln
    raw=zlib.decompress(idat); bpp={2:3,6:4}[ct]; stride=w*bpp
    out=bytearray(); prev=bytearray(stride); i=0
    for y in range(h):
        f=raw[i]; i+=1
        line=bytearray(raw[i:i+stride]); i+=stride
        if f==1:
            for x in range(bpp,stride): line[x]=(line[x]+line[x-bpp])&255
        elif f==2:
            for x in range(stride): line[x]=(line[x]+prev[x])&255
        elif f==3:
            for x in range(stride): line[x]=(line[x]+((line[x-bpp]+prev[x])//2 if x>=bpp else prev[x]//2))&255
        elif f==4:
            for x in range(stride):
                a=line[x-bpp] if x>=bpp else 0; b=prev[x]; c=prev[x-bpp] if x>=bpp else 0
                p0=a+b-c; pa=abs(p0-a); pb=abs(p0-b); pc=abs(p0-c)
                pr=a if pa<=pb and pa<=pc else (b if pb<=pc else c)
                line[x]=(line[x]+pr)&255
        out+=line; prev=line
    return w,h,bpp,out
w,h,bpp,out=decode(sys.argv[1])
def px(x,y):
    o=(y*w+x)*bpp; return tuple(out[o:o+bpp])
def fmt(t): return ','.join(str(v) for v in t)
print('desktop', w, h, 'px45', fmt(px(45,45)), 'px0', fmt(px(0,0)))
if len(sys.argv)>2 and __import__('os').path.exists(sys.argv[2]):
    w2,h2,bpp2,out2=decode(sys.argv[2])
    def px2(x,y):
        o=(y*w2+x)*bpp2; return tuple(out2[o:o+bpp2])
    print('occluded', w2, h2, 'px123_97', fmt(px2(123,97)))
PY
cat "$OUT/pixels.txt"

# ── rung 3: pointer (desktop-scope, virtual-pointer) ─────────────────────────
echo "=== rung 3: virtual-pointer click/scroll/drag ==="
cua_call click '{"session":"cua-probe","scope":"desktop","x":123,"y":97}' "$OUT/click_desktop.json"
sleep 0.4
cua_call scroll '{"session":"cua-probe","scope":"desktop","x":280,"y":243,"direction":"down","amount":3}' "$OUT/scroll_desktop.json"
sleep 0.4
cua_call drag '{"session":"cua-probe","scope":"desktop","from_x":80,"from_y":358,"to_x":360,"to_y":358,"steps":15,"duration_ms":400}' "$OUT/drag_desktop.json"
sleep 0.5

# ── rung 4: virtual-keyboard type into the focused entry ────────────────────
echo "=== rung 4: virtual-keyboard type ==="
cua_call click '{"session":"cua-probe","scope":"desktop","x":280,"y":163}' "$OUT/click_entry.json"
sleep 0.3
cua_call type_text '{"session":"cua-probe","scope":"desktop","text":"hello-cua"}' "$OUT/type_desktop.json"
sleep 0.4
cua_call press_key '{"session":"cua-probe","scope":"desktop","key":"return"}' "$OUT/press_desktop.json"
sleep 0.4
cua_call get_window_state "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"tree_format\":\"elements\",\"include_screenshot\":false}" "$OUT/window_state_after_type.json"

# ── expected refusals on window-scoped raw input ─────────────────────────────
echo "=== window-scoped raw input refusals ==="
cua_call click "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"x\":67,\"y\":57,\"delivery_mode\":\"foreground\"}" "$OUT/click_window_fg.json"
cua_call click "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"x\":470,\"y\":450}" "$OUT/click_window_bg.json"
cua_call type_text "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"text\":\"nope\"}" "$OUT/type_window_bg.json"
cua_call type_text "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"text\":\"fg-no\",\"delivery_mode\":\"foreground\"}" "$OUT/type_window_fg.json"
cua_call set_window_frame "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"x\":40,\"y\":40,\"width\":480,\"height\":460}" "$OUT/set_window_frame.json"

# ── rung 5: AT-SPI background actions on an occluded window ──────────────────
echo "=== rung 5: AT-SPI background actions on an occluded window ==="
GDK_BACKEND=wayland GTK_A11Y=atspi CUA_TEST_OCCLUDER=1 \
  CUA_TEST_APP_ID=org.viewport.CuaOccluder CUA_TEST_TITLE="Occluder Window" \
  "$GTK_FIXTURE" >"$LOGS/occluder.log" 2>&1 &
PIDS+=($!)
OCC_ID=
for _ in $(seq 60); do
  view_query "$OUT/view_query2.json"
  OCC_ID=$(view_id_by_title "$OUT/view_query2.json" "Occluder Window")
  [ -n "$OCC_ID" ] && break
  sleep 0.1
done
[ -n "$OCC_ID" ] || fail "occluder window never appeared"
"$VIEWPORT" msg --socket "$SOCK" -t view.layout --id "$OCC_ID" --x 0 --y 0 --width 1280 --height 720 >/dev/null 2>&1
sleep 0.4
# A press where only the occluder is present raises it above the target.
cua_call click '{"session":"cua-probe","scope":"desktop","x":1000,"y":600}' "$OUT/click_raise_occluder.json"
sleep 0.5
cua_call get_desktop_state "{\"session\":\"cua-probe\",\"screenshot_out_file\":\"$OUT/desktop_occluded.png\"}" "$OUT/desktop_occluded.json"
# Recompute the pixel lines now that the occluded screenshot exists.
python3 - "$OUT/desktop.png" "$OUT/desktop_occluded.png" > "$OUT/pixels.txt" <<'PY'
import struct,zlib,sys,os
def decode(path):
    data=open(path,'rb').read()
    w,h,bd,ct,comp,filt,inter=struct.unpack('>IIBBBBB', data[16:29])
    pos=8; idat=b''
    while pos<len(data):
        ln=struct.unpack('>I',data[pos:pos+4])[0]; typ=data[pos+4:pos+8]; body=data[pos+8:pos+8+ln]
        if typ==b'IDAT': idat+=body
        pos+=12+ln
    raw=zlib.decompress(idat); bpp={2:3,6:4}[ct]; stride=w*bpp
    out=bytearray(); prev=bytearray(stride); i=0
    for y in range(h):
        f=raw[i]; i+=1
        line=bytearray(raw[i:i+stride]); i+=stride
        if f==1:
            for x in range(bpp,stride): line[x]=(line[x]+line[x-bpp])&255
        elif f==2:
            for x in range(stride): line[x]=(line[x]+prev[x])&255
        elif f==3:
            for x in range(stride): line[x]=(line[x]+((line[x-bpp]+prev[x])//2 if x>=bpp else prev[x]//2))&255
        elif f==4:
            for x in range(stride):
                a=line[x-bpp] if x>=bpp else 0; b=prev[x]; c=prev[x-bpp] if x>=bpp else 0
                p0=a+b-c; pa=abs(p0-a); pb=abs(p0-b); pc=abs(p0-c)
                pr=a if pa<=pb and pa<=pc else (b if pb<=pc else c)
                line[x]=(line[x]+pr)&255
        out+=line; prev=line
    return w,h,bpp,out
w,h,bpp,out=decode(sys.argv[1])
def px(x,y):
    o=(y*w+x)*bpp; return tuple(out[o:o+bpp])
def fmt(t): return ','.join(str(v) for v in t)
print(f"desktop {w} {h} px45 {fmt(px(45,45))} px0 {fmt(px(0,0))}")
if os.path.exists(sys.argv[2]):
    w2,h2,bpp2,out2=decode(sys.argv[2])
    def px2(x,y):
        o=(y*w2+x)*bpp2; return tuple(out2[o:o+bpp2])
    print(f"occluded {w2} {h2} px123_97 {fmt(px2(123,97))}")
PY
cat "$OUT/pixels.txt"

cua_call get_window_state "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"tree_format\":\"elements\",\"include_screenshot\":false}" "$OUT/window_state_occluded.json"
BTN_TOKEN=$(python3 - "$OUT/window_state_occluded.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
print(next(e['element_token'] for e in d['elements'] if e.get('label')=='Activate Target'))
PY
)
ENTRY_TOKEN=$(python3 - "$OUT/window_state_occluded.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
print(next(e['element_token'] for e in d['elements'] if e.get('label')=='Value Field'))
PY
)
cua_call click "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"element_token\":\"$BTN_TOKEN\"}" "$OUT/click_atspi_occluded.json"
sleep 0.4
cua_call set_value "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"element_token\":\"$ENTRY_TOKEN\",\"value\":\"occluded-value\"}" "$OUT/set_value_occluded.json"
sleep 0.4
cua_call get_window_state "{\"session\":\"cua-probe\",\"pid\":$WPID,\"window_id\":$WID,\"tree_format\":\"elements\",\"include_screenshot\":false}" "$OUT/window_state_readback.json"
# Raw input while covered: must not reach the target window.
cua_call click '{"session":"cua-probe","scope":"desktop","x":123,"y":97}' "$OUT/click_desktop_occluded.json"
sleep 0.4

cp "$LOGS/gtk.log" "$OUT/gtk.log"

# ── matrix summary and assertions ────────────────────────────────────────────
python3 - "$OUT" "$CUA_VERSION" "$CUA_BIN_SHA256" <<'PY'
import json,os,sys,re
out,ver,cua_sha=sys.argv[1],sys.argv[2],sys.argv[3]
def j(name):
    with open(os.path.join(out,name)) as f: return json.load(f)
def raw(name):
    with open(os.path.join(out,name)) as f: return f.read().strip()
gtk=open(os.path.join(out,'gtk.log')).read().splitlines()
def marker_int(name):
    vals=[]
    for line in gtk:
        if line.startswith(name+' '):
            try: vals.append(float(line.split(' ',1)[1]))
            except ValueError: pass
    return vals
clicks=[int(x) for x in marker_int('BUTTON_CLICKED')]
scrolls=marker_int('SCROLL_CHANGED')
sliders=marker_int('SLIDER_CHANGED')
entry_changes=[l.split(' ',1)[1] for l in gtk if l.startswith('ENTRY_CHANGED ')]
acts=[l.split(' ',1)[1] for l in gtk if l.startswith('ENTRY_ACTIVATED ')]
pixels=dict()
for line in open(os.path.join(out,'pixels.txt')):
    parts=line.split()
    if parts:
        pixels[parts[0]]={parts[i]:parts[i+1] for i in range(1,len(parts)-1,2)}

rows=[]
failed=[]
def row(cap, ok, ev, gap=False):
    if ok:
        status='EXPECTED GAP' if gap else 'PASS'
    else:
        status='FAIL'
        failed.append(cap)
    rows.append((cap,status,ev))

hr=j('health_report.json')
wb=next((c for c in hr['checks'] if c['name']=='wayland_backend'), {})
row('health_report/wayland_backend',
    wb.get('status')=='pass' and 'virtual-pointer=true' in wb.get('message','') and hr.get('overall')=='ok',
    f"{wb.get('status')}: {wb.get('message')}")

lw=j('list_windows.json')['windows']
w=next((x for x in lw if 'Viewport CUA Test' in x.get('title','')), None)
row('discovery/foreign-toplevel+AT-SPI',
    bool(w) and w.get('pid') is not None and w.get('width')==480 and w.get('height')==460,
    f"pid={w.get('pid') if w else None} window_id={w.get('window_id') if w else None} {w.get('width') if w else '?'}x{w.get('height') if w else '?'} (bounds x/y={w.get('x') if w else '?'},{w.get('y') if w else '?'} from AT-SPI)")

desk_px=pixels.get('desktop',{})
row('capture/screencopy(output)',
    desk_px.get('px45') not in (None,'0,0,0,255') and desk_px.get('px0')=='0,0,0,255',
    f"PNG 1280x720; pixel(45,45)={desk_px.get('px45')} pixel(0,0)={desk_px.get('px0')}")

ws=j('window_state.json')
se=ws.get('screenshot_error') or {}
row('capture/toplevel(ext-image-copy)',
    se.get('code')=='surface_identity_unproven' and 'no compositor-attested window geometry is available' in se.get('reason',''),
    f"{se.get('code')}: {se.get('reason')}", gap=True)

cd=j('click_desktop.json')
row('pointer/click(virtual-pointer)',
    cd.get('route')=='global_input' and cd.get('summary','').startswith('Sent, effect not verified: Sent screen-absolute click at (123,97)') and clicks[:1]==[1],
    f"{cd.get('route')}: {cd.get('summary')}; GTK BUTTON_CLICKED={clicks}")

sc=j('scroll_desktop.json')
row('pointer/scroll(virtual-pointer)',
    sc.get('route')=='global_input' and bool(scrolls) and max(scrolls)>0,
    f"{sc.get('route')}: {sc.get('summary')}; SCROLL_CHANGED max={max(scrolls) if scrolls else None}")

dr=j('drag_desktop.json')
row('pointer/drag(virtual-pointer)',
    dr.get('route')=='global_input' and bool(sliders) and max(sliders)>20,
    f"{dr.get('route')}: {dr.get('summary')}; SLIDER_CHANGED max={max(sliders) if sliders else None}")

td=j('type_desktop.json')
rd=j('window_state_after_type.json')
rd_value=next((e.get('value') for e in rd.get('elements',[]) if e.get('label')=='Value Field'), None)
row('keyboard/type(virtual-keyboard via wtype)',
    td.get('route')=='global_input' and any('hello-cua' in v for v in entry_changes)
      and 'seedhello-cua' in acts and (rd_value or '').endswith('hello-cua'),
    f"{td.get('route')}: {td.get('summary')}; ENTRY_CHANGED contains hello-cua; ENTRY_ACTIVATED={acts[-1] if acts else None}; AT-SPI readback={rd_value!r}")

occl_px=pixels.get('occluded',{})
occl=j('click_atspi_occluded.json')
row('atspi/occluded_click',
    occl_px.get('px123_97')=='255,0,0,255' and occl.get('route')=='accessibility'
      and clicks[:2]==[1,2],
    f"occluder pixel(123,97)={occl_px.get('px123_97')}; route={occl.get('route')}: {occl.get('summary')}; GTK BUTTON_CLICKED={clicks}")

sv=j('set_value_occluded.json')
rb=j('window_state_readback.json')
rb_value=next((e.get('value') for e in rb.get('elements',[]) if e.get('label')=='Value Field'), None)
row('atspi/occluded_set_value',
    sv.get('route')=='accessibility' and sv.get('effect')=='confirmed'
      and rb_value=='occluded-value' and 'occluded-value' in entry_changes,
    f"{sv.get('route')}: {sv.get('effect')} readback={rb_value!r}; summary={sv.get('summary')}")

# Expected upstream / design gaps.
fg=json.loads(raw('click_window_fg.json'))
row('raw_input/window_fg_pixel_click',
    fg.get('code')=='screenshot_context_missing',
    f"{raw('click_window_fg.json').replace(chr(10),' ')}", gap=True)
bg=json.loads(raw('click_window_bg.json'))
row('raw_input/window_bg_click',
    bg.get('code')=='background_unavailable',
    f"background_unavailable: {bg.get('detail')}", gap=True)
tbg=json.loads(raw('type_window_bg.json'))
row('raw_input/window_bg_type',
    tbg.get('code')=='background_unavailable',
    f"background_unavailable: {tbg.get('detail')}", gap=True)
tfg=raw('type_window_fg.json')
row('raw_input/window_fg_type',
    tfg.startswith('foreground_unavailable: no trusted Wayland compositor adapter can confirm exact target window'),
    tfg, gap=True)
swf=raw('set_window_frame.json')
row('window_geometry/set_window_frame',
    swf.startswith('set_window_frame: this Wayland compositor exposes no protocol'),
    swf, gap=True)
row('raw_input/occluded_click_blocked',
    clicks==[1,2],
    f"GTK BUTTON_CLICKED={clicks} (no 3rd click after desktop click on the covered target)", gap=True)

print()
print(f"cua-driver {ver} sha256={cua_sha}")
print(f"{'CAPABILITY':<40} {'RESULT':<13} EVIDENCE")
for cap,status,ev in rows:
    print(f"{cap:<40} {status:<13} {ev}")
print()
print(f"artifacts: {out}")
if failed:
    print(f"FAILED: {', '.join(failed)}", file=sys.stderr)
    sys.exit(1)
print(f"matrix: {len(rows)} rungs, 0 failures")
PY
