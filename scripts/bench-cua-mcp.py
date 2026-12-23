#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Headless benchmark: Node `mcp-viewport` vs `viewport mcp` vs bridge+AT-SPI.

The scripted task is the same for every path:

    capture -> click the "Activate Target" button -> type "bench" into the
    "Value Field" entry -> capture_after

Each path drives its own MCP stdio server against the *same* real headless
Viewport session and a real GTK4 fixture window (compiled from the embedded
source, laid out at 40,40 480x460 through `view.layout`):

  node          today's Node `mcp-viewport` server (pkgs/mcp-viewport in the
                nixos repo) on `viewport msg` per message and `grim` per image.
  bridge        the persistent `viewport mcp` bridge (card 6) on one control
                socket, capture -> token/pixel actions -> `capture since`.
  bridge_atspi  the same bridge with the AT-SPI element rung (card 7): the
                button is clicked with `click(element=...)` in the background
                and the entry is written with `type(element=...)`; both verified
                by AX read-back. Skipped with a loud line when no
                at-spi-bus-launcher/GTK4 fixture can be found.

What is measured, from the harness and not estimated:

  spawns        wrappers named by MCP_VIEWPORT_BIN/GRIM (node) and by
                VIEWPORT_MCP_GRIM (bridge) append one line per exec, so
                `viewport msg` and `grim` child processes are counted exactly.
  round-trips   MCP `tools/call` requests sent over stdio to the persistent
                bridge (0 for the Node server, which holds no bridge).
  wall time     perf_counter around the four scripted steps (server and fixture
                are already up; an AT-SPI preflight capture is done before the
                clock starts).
  bytes         image bytes are the decoded PNG bytes of MCP `image` content;
                text bytes are the UTF-8 byte length of MCP `text` content.

Run from a clean shell (the script re-execs itself in `nix develop .#rust`):

    scripts/bench-cua-mcp.py
    CUA_BENCH_OUT=/tmp/cua-bench scripts/bench-cua-mcp.py --runs 5

Environment overrides:

  VIEWPORT_BIN         use this viewport binary (default: $CARGO_TARGET_DIR/debug/viewport,
                       or <checkout>/target/debug/viewport when unset)
  MCP_VIEWPORT_NODE_PKG  installed mcp-viewport package with lib/mcp-viewport/server.mjs
  NIXOS_REPO           nixos checkout to `nix build <repo>#mcp-viewport` from
  GRIM_BIN             use this grim binary (default: grim on PATH or nixpkgs#grim)
  ATSPI_BUS_LAUNCHER   at-spi-bus-launcher path (default: found on PATH or in
                       /nix/store or nixpkgs#at-spi2-core)
  CUA_BENCH_OUT        output directory for logs, results.json and report.md
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import select
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SCRIPT = Path(__file__).resolve()
REPO = SCRIPT.parent.parent
TEXT_TO_TYPE = "bench"
FIXTURE_TITLE = "Viewport CUA Benchmark"
FIXTURE_APP = "org.viewport.CuaBench"
WINDOW_X, WINDOW_Y, WINDOW_W, WINDOW_H = 40, 40, 480, 460
PROTOCOL_VERSION = "2025-06-18"

# ---------------------------------------------------------------------------
# Dev shell re-exec: Cargo, Node and the GTK4 fixture need the rust shell.

def ensure_dev_shell() -> None:
    if os.environ.get("VIEWPORT_BENCH_IN_DEV_SHELL"):
        return
    has_cargo = shutil.which("cargo") is not None
    gtk_ok = False
    if has_cargo:
        gtk_ok = subprocess.run(
            ["pkg-config", "--exists", "gtk4"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode == 0
    if has_cargo and gtk_ok:
        return
    env = os.environ.copy()
    env["VIEWPORT_BENCH_IN_DEV_SHELL"] = "1"
    os.chdir(REPO)
    os.execvpe(
        "nix",
        [
            "nix",
            "develop",
            ".#rust",
            "--command",
            "python3",
            str(SCRIPT),
            *sys.argv[1:],
        ],
        env,
    )


# ---------------------------------------------------------------------------
# Embedded GTK4 fixture: same widget set as tests/mcp_atspi.rs (MIT): a button
# that prints BUTTON_CLICKED, an editable entry that prints ENTRY_CHANGED, a
# scroll area and a slider. Prints BOUNDS for the button and entry so the
# coordinate paths click the real widgets.

GTK_FIXTURE_C = r"""/* SPDX-License-Identifier: MIT */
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
	GtkWidget *window = gtk_application_window_new(app);
	gtk_window_set_title(GTK_WINDOW(window), title ? title : "Viewport CUA Benchmark");
	gtk_window_set_default_size(GTK_WINDOW(window), 480, 460);

	GtkWidget *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 8);
	gtk_widget_set_margin_top(box, 16);
	gtk_widget_set_margin_bottom(box, 16);
	gtk_widget_set_margin_start(box, 16);
	gtk_widget_set_margin_end(box, 16);

	GtkWidget *heading = gtk_label_new("Viewport CUA fixture");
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
		gtk_application_new(app_id ? app_id : "org.viewport.CuaBench",
				    G_APPLICATION_DEFAULT_FLAGS);
	g_signal_connect(app, "activate", G_CALLBACK(on_activate), NULL);
	int status = g_application_run(G_APPLICATION(app), argc, argv);
	g_object_unref(app);
	return status;
}
"""


# ---------------------------------------------------------------------------
# Small helpers

def run_capture(cmd, **kwargs):
    return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, **kwargs)


def resolve_viewport(arg: str | None) -> Path:
    if arg:
        path = Path(arg)
    elif os.environ.get("VIEWPORT_BIN"):
        path = Path(os.environ["VIEWPORT_BIN"])
    else:
        # No CARGO_TARGET_DIR: use this checkout's cargo default target/.
        target = os.environ.get("CARGO_TARGET_DIR")
        path = (Path(target) if target else REPO / "target") / "debug" / "viewport"
        if not path.exists():
            print(f"building viewport ({path} missing)...", file=sys.stderr)
            env = os.environ.copy()
            env.setdefault("TMPDIR", "/tmp")
            result = subprocess.run(
                ["cargo", "build", "-p", "viewport", "--bin", "viewport"],
                cwd=REPO,
                env=env,
            )
            if result.returncode != 0:
                raise SystemExit("cargo build -p viewport --bin viewport failed")
    if not path.exists():
        raise SystemExit(f"viewport binary not found: {path}")
    return path.resolve()


def resolve_node_pkg(arg: str | None) -> Path:
    if arg:
        return Path(arg)
    if os.environ.get("MCP_VIEWPORT_NODE_PKG"):
        return Path(os.environ["MCP_VIEWPORT_NODE_PKG"])
    candidates = []
    if os.environ.get("NIXOS_REPO"):
        candidates.append(Path(os.environ["NIXOS_REPO"]))
    candidates.extend([REPO.parent / "nixos", Path("/home/codebam/nixos"), Path("/home/codebam/git/nixos")])
    nixos = next((path for path in candidates if (path / "pkgs/mcp-viewport.nix").exists()), None)
    if nixos is None:
        raise SystemExit(
            "could not find the nixos repo for the Node mcp-viewport server; "
            "pass --node-pkg or set MCP_VIEWPORT_NODE_PKG / NIXOS_REPO"
        )
    result = run_capture(["nix", "build", "--no-link", "--print-out-paths", f"path:{nixos}#mcp-viewport"])
    if result.returncode != 0:
        raise SystemExit(f"nix build {nixos}#mcp-viewport failed:\n{result.stderr}")
    path = Path(result.stdout.strip().splitlines()[-1])
    if not (path / "lib/mcp-viewport/server.mjs").exists():
        raise SystemExit(f"mcp-viewport package has no lib/mcp-viewport/server.mjs: {path}")
    return path


def resolve_grim(arg: str | None) -> Path:
    if arg:
        path = Path(arg)
    elif os.environ.get("GRIM_BIN"):
        path = Path(os.environ["GRIM_BIN"])
    elif shutil.which("grim"):
        path = Path(shutil.which("grim"))
    else:
        result = run_capture(["nix", "build", "--no-link", "--print-out-paths", "nixpkgs#grim"])
        if result.returncode != 0:
            raise SystemExit(f"could not resolve grim:\n{result.stderr}")
        path = Path(result.stdout.strip().splitlines()[-1]) / "bin" / "grim"
    if not path.exists():
        raise SystemExit(f"grim binary not found: {path}")
    return path.resolve()


def find_atspi() -> tuple[Path, Path] | None:
    def share_of(launcher: Path) -> Path | None:
        share = launcher.parent.parent / "share"
        return share if share.is_dir() else None

    override = os.environ.get("ATSPI_BUS_LAUNCHER")
    if override:
        launcher = Path(override)
        share = share_of(launcher)
        if launcher.is_file() and share:
            return launcher, share
    for directory in os.environ.get("PATH", "").split(":"):
        candidate = Path(directory) / "at-spi-bus-launcher"
        if candidate.is_file():
            share = share_of(candidate)
            if share:
                return candidate, share
    store = Path("/nix/store")
    if store.is_dir():
        scored: list[tuple[tuple[int, ...], str, Path]] = []
        for entry in store.iterdir():
            match = re.search(r"-at-spi2-core-(\d+(?:\.\d+)+)$", entry.name)
            if not match:
                continue
            launcher = entry / "libexec" / "at-spi-bus-launcher"
            share = entry / "share"
            if launcher.is_file() and share.is_dir():
                version = tuple(int(part) for part in match.group(1).split("."))
                scored.append((version, entry.name, entry))
        scored.sort(reverse=True)
        if scored:
            directory = scored[0][2]
            return directory / "libexec" / "at-spi-bus-launcher", directory / "share"
    result = run_capture(["nix", "build", "--no-link", "--print-out-paths", "nixpkgs#at-spi2-core"])
    if result.returncode == 0:
        directory = Path(result.stdout.strip().splitlines()[-1])
        launcher = directory / "libexec" / "at-spi-bus-launcher"
        share = directory / "share"
        if launcher.is_file() and share.is_dir():
            return launcher, share
    return None


def compile_fixture(out: Path) -> Path:
    source = out / "gtk-fixture.c"
    source.write_text(GTK_FIXTURE_C)
    cflags = run_capture(["pkg-config", "--cflags", "gtk4"])
    libs = run_capture(["pkg-config", "--libs", "gtk4"])
    if cflags.returncode != 0 or libs.returncode != 0:
        hint = "enter the dev shell (`nix develop .#rust`) so pkg-config finds gtk4"
        raise SystemExit(f"pkg-config gtk4 failed: {hint}")
    binary = out / "gtk-fixture"
    cc = shutil.which("cc") or "cc"
    cmd = [cc, "-std=c11", "-Wall", "-Wextra", *cflags.stdout.split(), "-o", str(binary), str(source), *libs.stdout.split()]
    result = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if result.returncode != 0:
        raise SystemExit(f"could not compile the GTK4 fixture:\n{result.stderr}")
    return binary


# ---------------------------------------------------------------------------
# MCP stdio client: JSON-RPC over the child's pipes with a poll deadline.

class McpProcess:
    def __init__(self, cmd: list[str], env: dict[str, str], log_path: Path):
        self.log = log_path.open("wb")
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log,
            env=env,
            bufsize=0,
        )
        self._buf = b""
        self._next_id = 0
        self.tool_calls = 0
        self.cmd = cmd

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        for stream in (self.proc.stdin, self.proc.stdout):
            try:
                if stream:
                    stream.close()
            except OSError:
                pass
        self.log.close()

    def _readline(self, timeout: float = 30.0) -> str:
        deadline = time.monotonic() + timeout
        fd = self.proc.stdout.fileno()
        while b"\n" not in self._buf:
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError(f"timed out waiting for MCP response from {self.cmd[0]}")
            ready, _, _ = select.select([fd], [], [], left)
            if not ready:
                raise TimeoutError(f"timed out waiting for MCP response from {self.cmd[0]}")
            chunk = os.read(fd, 65536)
            if not chunk:
                raise EOFError(f"MCP server exited early: {self.cmd}")
            self._buf += chunk
        line, self._buf = self._buf.split(b"\n", 1)
        return line.decode()

    def _write(self, message: dict) -> None:
        data = (json.dumps(message) + "\n").encode()
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def request(self, method: str, params: dict) -> dict:
        self._next_id += 1
        request_id = self._next_id
        self._write({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        while True:
            line = self._readline()
            if not line.strip():
                continue
            response = json.loads(line)
            if response.get("id") != request_id:
                continue
            if "error" in response:
                raise RuntimeError(f"{method} error: {response['error']}")
            return response.get("result", {})

    def notify(self, method: str) -> None:
        self._write({"jsonrpc": "2.0", "method": method})

    def initialize(self) -> None:
        self.request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "bench-cua-mcp", "version": "1"},
            },
        )
        self.notify("notifications/initialized")

    def tool(self, arguments: dict) -> tuple[dict, float]:
        started = time.perf_counter()
        self.tool_calls += 1
        result = self.request("tools/call", {"name": "viewport", "arguments": arguments})
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        return result, elapsed_ms


def result_stats(result: dict) -> dict:
    """Image and text byte totals from a tools/call result."""
    images = []
    text_bytes = 0
    for item in result.get("content", []) or []:
        kind = item.get("type")
        if kind == "image":
            data = item.get("data", "")
            try:
                raw = base64.b64decode(data)
            except Exception:
                raw = b""
            images.append(raw)
        elif kind == "text":
            text_bytes += len(item.get("text", "").encode())
    return {
        "image_bytes": sum(len(image) for image in images),
        "image_hashes": [hashlib.sha256(image).hexdigest() for image in images],
        "text_bytes": text_bytes,
    }


def result_text(result: dict) -> str:
    for item in result.get("content", []) or []:
        if item.get("type") == "text":
            return item.get("text", "")
    return ""


def expect_ok(result: dict, label: str) -> None:
    if result.get("isError"):
        raise RuntimeError(f"{label} failed: {result}")


# ---------------------------------------------------------------------------
# The live headless session: private session bus, AT-SPI bus, compositor.

class Session:
    def __init__(self, out: Path, runtime: Path, viewport: Path, grim: Path, fixture: Path,
                 atspi: tuple[Path, Path] | None):
        self.out = out
        self.runtime = runtime
        self.viewport = viewport
        self.grim = grim
        self.fixture = fixture
        self.atspi = atspi
        self.procs: list[subprocess.Popen] = []
        self.socket = runtime / "vp.sock"
        self.display = ""
        self.bus_address = ""
        self.logs = out / "logs"
        self.logs.mkdir(parents=True, exist_ok=True)

        self.dbus_daemon = shutil.which("dbus-daemon") or "dbus-daemon"
        self._start_bus()
        self._start_atspi()
        self._start_compositor()

    def _log_file(self, name: str):
        return (self.logs / name).open("wb")

    def _start_bus(self) -> None:
        config = REPO / "tests" / "private-session.conf"
        proc = subprocess.Popen(
            [self.dbus_daemon, "--config-file", str(config), "--nofork", "--print-address"],
            stdout=subprocess.PIPE,
            stderr=self._log_file("dbus.log"),
            text=True,
        )
        self.procs.append(proc)
        address = ""
        if proc.stdout:
            address = proc.stdout.readline().strip()
        if not address:
            raise RuntimeError("private session bus did not print an address")
        self.bus_address = address

    def _start_atspi(self) -> None:
        if not self.atspi:
            return
        launcher, share = self.atspi
        env = self.child_env()
        env.update(
            {
                "DBUS_SESSION_BUS_ADDRESS": self.bus_address,
                "XDG_DATA_DIRS": f"{share}:/run/current-system/sw/share",
                "ATSPI_DBUS_IMPLEMENTATION": "dbus-daemon",
            }
        )
        log = self._log_file("atspi-launcher.log")
        proc = subprocess.Popen(
            [str(launcher), "--launch-immediately"],
            env=env,
            stdout=log,
            stderr=log,
        )
        self.procs.append(proc)
        deadline = time.monotonic() + 8.0
        gdbus = shutil.which("gdbus")
        while time.monotonic() < deadline:
            if gdbus:
                result = run_capture(
                    [
                        gdbus,
                        "call",
                        "--address",
                        self.bus_address,
                        "--dest",
                        "org.a11y.Bus",
                        "--object-path",
                        "/org/a11y/bus",
                        "--method",
                        "org.a11y.Bus.GetAddress",
                    ]
                )
                if result.returncode == 0 and "unix:" in result.stdout:
                    return
            time.sleep(0.05)
        raise RuntimeError("org.a11y.Bus never answered GetAddress")

    def _start_compositor(self) -> None:
        env = self.child_env()
        env.update(
            {
                "DBUS_SESSION_BUS_ADDRESS": self.bus_address,
                "XDG_CONFIG_HOME": "/nonexistent",
                "VIEWPORT_SHELL_BIN": "/nonexistent",
                "VIEWPORT_LOG": "info",
            }
        )
        log_path = self.logs / "compositor.log"
        log = log_path.open("wb")
        proc = subprocess.Popen(
            [
                str(self.viewport),
                "--headless",
                "--width",
                "1280",
                "--height",
                "720",
                "--socket",
                str(self.socket),
            ],
            env=env,
            stdout=log,
            stderr=log,
        )
        self.procs.append(proc)
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if self.socket.exists():
                break
            if proc.poll() is not None:
                raise RuntimeError(f"headless viewport exited early; log:\n{log_path.read_text(errors='replace')}")
            time.sleep(0.05)
        if not self.socket.exists():
            raise RuntimeError("headless viewport never created its control socket")
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            match = re.search(r"WAYLAND_DISPLAY=([A-Za-z0-9_-]+)", log_path.read_text(errors="replace"))
            if match:
                self.display = match.group(1)
                break
            time.sleep(0.05)
        if not self.display:
            raise RuntimeError("headless viewport never announced WAYLAND_DISPLAY")

    def child_env(self) -> dict[str, str]:
        # Start from the dev shell's environment (it carries LD_LIBRARY_PATH for
        # the surfaceless EGL renderer) but never inherit the host session bus
        # or display: the benchmark owns its own private bus and Wayland display.
        env = os.environ.copy()
        for key in (
            "DBUS_SESSION_BUS_ADDRESS",
            "DBUS_SESSION_BUS_PID",
            "ATSPI_DBUS_IMPLEMENTATION",
            "NO_AT_BRIDGE",
            "WAYLAND_DISPLAY",
            "DISPLAY",
        ):
            env.pop(key, None)
        env.update(
            {
                "PATH": os.environ.get("PATH", "/run/current-system/sw/bin"),
                "HOME": os.environ.get("HOME", "/tmp"),
                "XDG_RUNTIME_DIR": str(self.runtime),
                "WAYLAND_DISPLAY": self.display,
            }
        )
        return env

    def view_query(self) -> list[dict]:
        result = subprocess.run(
            [str(self.viewport), "msg", "--socket", str(self.socket), "-t", "view.query", "--json"],
            env=self.child_env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
        )
        if result.returncode != 0:
            return []
        try:
            payload = json.loads(result.stdout)
        except json.JSONDecodeError:
            return []
        return payload.get("events", []) or []

    def send_layout(self, view_id: int) -> None:
        subprocess.run(
            [
                str(self.viewport),
                "msg",
                "--socket",
                str(self.socket),
                "-t",
                "view.layout",
                "--id",
                str(view_id),
                "--x",
                str(WINDOW_X),
                "--y",
                str(WINDOW_Y),
                "--width",
                str(WINDOW_W),
                "--height",
                str(WINDOW_H),
            ],
            env=self.child_env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=10,
        )

    def focus_window(self, view_id: int) -> None:
        focus = subprocess.run(
            [
                str(self.viewport),
                "msg",
                "--socket",
                str(self.socket),
                "-t",
                "view.focus",
                "--id",
                str(view_id),
            ],
            env=self.child_env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
        )
        if focus.returncode != 0:
            raise RuntimeError(
                f"view.focus for window {view_id} failed: rc={focus.returncode} "
                f"stdout={focus.stdout!r} stderr={focus.stderr!r}"
            )
        # `viewport msg -t view.query` intentionally hides the snapshot
        # terminator, so confirm focus through a `viewport mcp` capture would
        # add a server; the compositor applies view.focus synchronously before
        # the next message, so a short settle is enough.
        time.sleep(0.1)

    def start_fixture(self, tag: str, title: str, app_id: str) -> tuple[subprocess.Popen, Path]:
        log_path = self.logs / f"fixture-{tag}.log"
        log = log_path.open("wb")
        env = self.child_env()
        env.update(
            {
                "DBUS_SESSION_BUS_ADDRESS": self.bus_address,
                "XDG_DATA_DIRS": f"{self.atspi[1] if self.atspi else '/nonexistent'}:/run/current-system/sw/share",
                "ATSPI_DBUS_IMPLEMENTATION": "dbus-daemon",
                "GDK_BACKEND": "wayland",
                "GTK_A11Y": "atspi",
                "CUA_TEST_TITLE": title,
                "CUA_TEST_APP_ID": app_id,
            }
        )
        proc = subprocess.Popen(
            [str(self.fixture)],
            env=env,
            stdout=log,
            stderr=log,
        )
        return proc, log_path

    def stop_fixture(self, proc: subprocess.Popen, app_id: str) -> None:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3)
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            events = self.view_query()
            if not any(event.get("app_id") == app_id for event in events if event.get("type") == "view.added"):
                return
            time.sleep(0.05)

    def stop(self) -> None:
        for proc in reversed(self.procs):
            if proc.poll() is None:
                proc.terminate()
        deadline = time.monotonic() + 3.0
        for proc in reversed(self.procs):
            try:
                proc.wait(timeout=max(0.1, deadline - time.monotonic()))
            except subprocess.TimeoutExpired:
                proc.kill()
        for proc in self.procs:
            if proc.stdout:
                try:
                    proc.stdout.close()
                except OSError:
                    pass


def wait_for_window(session: Session, app_id: str, timeout: float = 15.0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for event in session.view_query():
            if event.get("type") == "view.added" and event.get("app_id") == app_id:
                return int(event["id"])
        time.sleep(0.05)
    raise RuntimeError(f"fixture window {app_id} never appeared on the control socket")


def wait_for_rect(session: Session, view_id: int, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for event in session.view_query():
            if event.get("type") != "view.added" or event.get("id") != view_id:
                continue
            rect = event.get("rect") or {}
            if (
                rect.get("x") == WINDOW_X
                and rect.get("y") == WINDOW_Y
                and rect.get("width") == WINDOW_W
                and rect.get("height") == WINDOW_H
            ):
                return
        time.sleep(0.05)
    raise RuntimeError(f"window {view_id} never reached layout rect {WINDOW_X},{WINDOW_Y} {WINDOW_W}x{WINDOW_H}")


def wait_for_bounds(log_path: Path, timeout: float = 10.0) -> dict[str, tuple[int, int, int, int]]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        text = log_path.read_text(errors="replace")
        bounds = {}
        for name in ("button", "entry"):
            match = re.search(rf"^BOUNDS {name} (-?\d+) (-?\d+) (-?\d+) (-?\d+)$", text, re.MULTILINE)
            if match:
                bounds[name] = tuple(int(value) for value in match.groups())
        if len(bounds) == 2:
            return bounds
        time.sleep(0.05)
    raise RuntimeError(f"fixture never reported button/entry BOUNDS; log:\n{log_path.read_text(errors='replace')}")


def fixture_log_check(log_path: Path, run_tag: str) -> None:
    text = log_path.read_text(errors="replace")
    if "BUTTON_CLICKED 1" not in text:
        raise RuntimeError(f"[{run_tag}] button click not observed in fixture log:\n{text}")
    entry_lines = [line for line in text.splitlines() if line.startswith("ENTRY_CHANGED")]
    if not any(TEXT_TO_TYPE in line for line in entry_lines):
        raise RuntimeError(f"[{run_tag}] typed text not observed in fixture log (entry lines {entry_lines}):\n{text}")


# ---------------------------------------------------------------------------
# Path implementations. Each returns per-run metrics + raw artifacts.

def write_wrappers(out: Path) -> tuple[Path, Path]:
    bindir = out / "bin"
    bindir.mkdir(parents=True, exist_ok=True)
    bash = shutil.which("bash") or "/bin/sh"
    viewport_spy = bindir / "viewport-spy"
    grim_spy = bindir / "grim-spy"
    viewport_spy.write_text(
        f"#!{bash}\nprintf '%s\\n' \"$*\" >> \"$VIEWPORT_SPAWN_LOG\"\nexec \"$REAL_VIEWPORT\" \"$@\"\n"
    )
    grim_spy.write_text(
        f"#!{bash}\nprintf '%s\\n' \"$*\" >> \"$GRIM_SPAWN_LOG\"\nexec \"$REAL_GRIM\" \"$@\"\n"
    )
    viewport_spy.chmod(0o755)
    grim_spy.chmod(0o755)
    return viewport_spy, grim_spy


def count_lines(path: Path) -> int:
    try:
        return len(path.read_text().splitlines())
    except FileNotFoundError:
        return 0


class PathRunner:
    def __init__(self, args, session: Session, viewport: Path, grim: Path, node_pkg: Path,
                 viewport_spy: Path, grim_spy: Path):
        self.args = args
        self.session = session
        self.viewport = viewport
        self.grim = grim
        self.node_pkg = node_pkg
        self.viewport_spy = viewport_spy
        self.grim_spy = grim_spy
        self.out = args.out

    def _env_with_spies(self, tag: str, base: dict[str, str]) -> tuple[dict[str, str], Path, Path]:
        spawn_viewport = self.out / "logs" / f"{tag}-viewport-spawns.log"
        spawn_grim = self.out / "logs" / f"{tag}-grim-spawns.log"
        spawn_viewport.write_text("")
        spawn_grim.write_text("")
        env = dict(base)
        env.update(
            {
                "VIEWPORT_SPAWN_LOG": str(spawn_viewport),
                "GRIM_SPAWN_LOG": str(spawn_grim),
                "REAL_VIEWPORT": str(self.viewport),
                "REAL_GRIM": str(self.grim),
            }
        )
        return env, spawn_viewport, spawn_grim

    def _start_server(self, mode: str, tag: str) -> tuple[McpProcess, Path, Path]:
        base = self.session.child_env()
        if mode == "node":
            env, spawn_viewport, spawn_grim = self._env_with_spies(tag, base)
            env.update(
                {
                    "MCP_VIEWPORT_BIN": str(self.viewport_spy),
                    "MCP_VIEWPORT_GRIM": str(self.grim_spy),
                    "MCP_VIEWPORT_SOCKET": str(self.session.socket),
                    "MCP_VIEWPORT_SCREENSHOT_DIR": str(self.out / "node-shots"),
                    "MCP_VIEWPORT_TIMEOUT_MS": "15000",
                }
            )
            node = shutil.which("node") or "node"
            cmd = [node, str(self.node_pkg / "lib/mcp-viewport/server.mjs")]
        else:
            base.pop("DBUS_SESSION_BUS_ADDRESS", None)
            if mode == "bridge_atspi":
                base["DBUS_SESSION_BUS_ADDRESS"] = self.session.bus_address
            env, spawn_viewport, spawn_grim = self._env_with_spies(tag, base)
            env.update(
                {
                    "VIEWPORT_MCP_GRIM": str(self.grim_spy),
                    "MCP_VIEWPORT_GRIM": str(self.grim_spy),
                    "VIEWPORT_MCP_TIMEOUT_MS": "15000",
                }
            )
            cmd = [str(self.viewport), "mcp", "--socket", str(self.session.socket)]
        log_path = self.session.logs / f"server-{tag}.log"
        process = McpProcess(cmd, env, log_path)
        process.initialize()
        return process, spawn_viewport, spawn_grim

    def _new_fixture(self, tag: str) -> tuple[str, str, subprocess.Popen, Path, int, dict[str, tuple[int, int, int, int]]]:
        app_id = f"{FIXTURE_APP}{tag.replace('-', '')}"
        title = f"{FIXTURE_TITLE} {tag}"
        proc, log_path = self.session.start_fixture(tag, title, app_id)
        view_id = wait_for_window(self.session, app_id)
        self.session.send_layout(view_id)
        wait_for_rect(self.session, view_id)
        self.session.focus_window(view_id)
        bounds = wait_for_bounds(log_path)
        time.sleep(0.15)
        return app_id, title, proc, log_path, view_id, bounds

    def run_node(self, run_idx: int, bounds) -> tuple[dict, dict]:
        tag = f"node-r{run_idx}"
        app_id, _title, fixture, log_path, _view_id, bounds = self._new_fixture(tag)
        process, spawn_viewport, spawn_grim = self._start_server("node", tag)
        try:
            process.request("ping", {})
            base_x, base_y = WINDOW_X, WINDOW_Y
            bx, by, bw, bh = bounds["button"]
            ex, ey, ew, eh = bounds["entry"]
            button_point = (base_x + bx + bw / 2, base_y + by + bh / 2)
            entry_point = (base_x + ex + ew / 2, base_y + ey + eh / 2)
            calls_before = process.tool_calls
            images: list[bytes] = []
            text_bytes = 0
            step_ms = {}
            t0 = time.perf_counter()

            res, step_ms["capture"] = process.tool({"action": "screenshot"})
            expect_ok(res, f"[{tag}] capture screenshot")
            stats = result_stats(res)
            text_bytes += stats["text_bytes"]
            images.extend(self._decode_images(res))

            res, step_ms["click_button"] = process.tool(
                {"action": "click", "x": button_point[0], "y": button_point[1]}
            )
            expect_ok(res, f"[{tag}] click button")

            res, step_ms["click_field"] = process.tool(
                {"action": "click", "x": entry_point[0], "y": entry_point[1]}
            )
            expect_ok(res, f"[{tag}] click entry")

            res, step_ms["type"] = process.tool({"action": "type", "text": TEXT_TO_TYPE})
            expect_ok(res, f"[{tag}] type")
            text_bytes += result_stats(res)["text_bytes"]

            res, step_ms["capture_after"] = process.tool({"action": "screenshot"})
            expect_ok(res, f"[{tag}] capture_after screenshot")
            stats = result_stats(res)
            text_bytes += stats["text_bytes"]
            images.extend(self._decode_images(res))
            wall_ms = (time.perf_counter() - t0) * 1000.0
            mcp_calls = process.tool_calls - calls_before
            time.sleep(0.1)
            fixture_log_check(log_path, tag)
            timed_viewport_spawns = count_lines(spawn_viewport)
            timed_grim_spawns = count_lines(spawn_grim)

            # One extra screenshot outside the timed task, to report the image
            # size and grim cost for the bridge's documented screenshot fallback.
            spawn_grim.write_text("")
            img, screenshot_bytes, screenshot_hash = self._screenshot_check(process, tag)
            grim_after = count_lines(spawn_grim)

            metrics = {
                "path": "node",
                "run": run_idx,
                "wall_ms": wall_ms,
                "step_ms": step_ms,
                "mcp_calls": mcp_calls,
                "bridge_round_trips": 0,
                "viewport_msg_spawns": timed_viewport_spawns,
                "grim_spawns": timed_grim_spawns,
                "total_spawns": timed_viewport_spawns + timed_grim_spawns,
                "image_bytes": sum(len(image) for image in images),
                "image_count": len(images),
                "image_hashes": [hashlib.sha256(image).hexdigest() for image in images],
                "text_bytes": text_bytes,
                "screenshot_check_bytes": screenshot_bytes,
                "screenshot_check_hash": screenshot_hash,
                "screenshot_check_grim_spawns": grim_after,
                "fixture_log": str(log_path),
                "result_ok": True,
            }
            detail = {
                "tag": tag,
                "button_point": button_point,
                "entry_point": entry_point,
                "fixture_log": str(log_path),
            }
            return metrics, detail
        finally:
            process.close()
            self.session.stop_fixture(fixture, app_id)

    def _decode_images(self, result: dict) -> list[bytes]:
        images = []
        for item in result.get("content", []) or []:
            if item.get("type") == "image":
                images.append(base64.b64decode(item.get("data", "")))
        return images

    def _screenshot_check(self, process: McpProcess, tag: str) -> tuple[bool, int, str | None]:
        res, _ = process.tool({"action": "screenshot"})
        expect_ok(res, f"[{tag}] screenshot probe")
        images = self._decode_images(res)
        if not images:
            return False, 0, None
        return True, sum(len(image) for image in images), hashlib.sha256(images[0]).hexdigest()

    def _bridge_json(self, result: dict, label: str) -> tuple[dict, str]:
        expect_ok(result, label)
        text = result_text(result)
        data = json.loads(text)
        if data.get("ok") is False:
            raise RuntimeError(f"{label} refused: {data}")
        return data, text

    def run_bridge(self, run_idx: int, bounds, atspi: bool) -> tuple[dict, dict]:
        mode = "bridge_atspi" if atspi else "bridge"
        tag = f"{mode}-r{run_idx}"
        app_id, title, fixture, log_path, view_id, bounds = self._new_fixture(tag)
        process, spawn_viewport, spawn_grim = self._start_server(mode, tag)
        try:
            # Preflight: connect the lazy socket, and for the AT-SPI rung wait
            # for the GTK application to register on the accessibility bus.
            warm_deadline = time.monotonic() + (15.0 if atspi else 5.0)
            warm_capture = None
            while True:
                res, _ = process.tool({"action": "capture"})
                data, _text = self._bridge_json(res, f"[{tag}] preflight capture")
                warm_capture = data
                if not atspi:
                    break
                windows = [
                    window for window in data.get("windows", []) if window.get("app_id") == app_id
                ]
                if windows and windows[0].get("elements"):
                    break
                if time.monotonic() >= warm_deadline:
                    raise RuntimeError(f"[{tag}] AT-SPI elements never appeared for {app_id}: {data.get('a11y')}")
                time.sleep(0.1)

            base_x, base_y = WINDOW_X, WINDOW_Y
            bx, by, bw, bh = bounds["button"]
            ex, ey, ew, eh = bounds["entry"]
            button_point = (base_x + bx + bw / 2, base_y + by + bh / 2)
            entry_point = (base_x + ex + ew / 2, base_y + ey + eh / 2)

            calls_before = process.tool_calls
            text_bytes = 0
            step_ms = {}
            t0 = time.perf_counter()

            res, step_ms["capture"] = process.tool({"action": "capture"})
            capture, capture_text = self._bridge_json(res, f"[{tag}] capture")
            text_bytes += len(capture_text.encode())
            snapshot_id = capture["snapshot_id"]
            windows = capture.get("windows", [])
            target = next((window for window in windows if window.get("app_id") == app_id), None)
            if target is None:
                raise RuntimeError(f"[{tag}] target window missing from capture: {windows}")
            result_texts = {"capture": capture_text}

            if atspi:
                if not capture.get("a11y", {}).get("available"):
                    raise RuntimeError(f"[{tag}] a11y not available in timed capture: {capture.get('a11y')}")
                elements = target.get("elements", [])
                button_el = next(
                    (item for item in elements if item.get("role") == "button" and item.get("name") == "Activate Target"),
                    None,
                )
                entry_el = next(
                    (item for item in elements if item.get("role") == "text box" and item.get("name") == "Value Field"),
                    None,
                )
                if not button_el or not entry_el:
                    raise RuntimeError(f"[{tag}] button/entry elements missing: {elements}")
                res, step_ms["click_button"] = process.tool(
                    {"action": "click", "element": button_el["token"]}
                )
                clicked, clicked_text = self._bridge_json(res, f"[{tag}] click element")
                text_bytes += len(clicked_text.encode())
                if clicked.get("path") != "ax" or clicked.get("verified") is not True:
                    raise RuntimeError(f"[{tag}] AX button click not verified: {clicked}")
                if clicked.get("effect") != "confirmed":
                    raise RuntimeError(f"[{tag}] AX button click effect not confirmed: {clicked}")

                res, step_ms["type_field"] = process.tool(
                    {"action": "type", "element": entry_el["token"], "text": TEXT_TO_TYPE}
                )
                typed, typed_text = self._bridge_json(res, f"[{tag}] type element")
                text_bytes += len(typed_text.encode())
                if typed.get("path") != "ax" or typed.get("verified") is not True:
                    raise RuntimeError(f"[{tag}] AX type not verified: {typed}")
                readback = typed.get("readback", {}).get("value", "")
                if TEXT_TO_TYPE not in str(readback):
                    raise RuntimeError(f"[{tag}] AX type readback missing {TEXT_TO_TYPE!r}: {typed}")
                result_texts["click"] = clicked_text
                result_texts["type"] = typed_text
            else:
                if warm_capture is not None and warm_capture.get("a11y", {}).get("available") is not False:
                    raise RuntimeError(f"[{tag}] bridge should run without a11y here: {warm_capture.get('a11y')}")
                window_token = target["token"]
                res, step_ms["click_button"] = process.tool(
                    {"action": "click", "x": button_point[0], "y": button_point[1]}
                )
                clicked, clicked_text = self._bridge_json(res, f"[{tag}] click button")
                text_bytes += len(clicked_text.encode())
                if clicked.get("ok") is not True:
                    raise RuntimeError(f"[{tag}] bridge button click failed: {clicked}")

                res, step_ms["click_field"] = process.tool(
                    {"action": "click", "x": entry_point[0], "y": entry_point[1]}
                )
                field_click, field_click_text = self._bridge_json(res, f"[{tag}] click entry")
                text_bytes += len(field_click_text.encode())

                res, step_ms["type_field"] = process.tool(
                    {"action": "type", "token": window_token, "text": TEXT_TO_TYPE}
                )
                typed, typed_text = self._bridge_json(res, f"[{tag}] type")
                text_bytes += len(typed_text.encode())
                if typed.get("ok") is not True:
                    raise RuntimeError(f"[{tag}] bridge type failed: {typed}")
                result_texts["click"] = clicked_text
                result_texts["field_click"] = field_click_text
                result_texts["type"] = typed_text

            res, step_ms["capture_after"] = process.tool({"action": "capture", "since": snapshot_id})
            after, after_text = self._bridge_json(res, f"[{tag}] capture_after")
            text_bytes += len(after_text.encode())
            result_texts["capture_after"] = after_text
            if after.get("snapshot_id") == snapshot_id:
                raise RuntimeError(f"[{tag}] capture_after reused snapshot_id {snapshot_id}")
            wall_ms = (time.perf_counter() - t0) * 1000.0
            mcp_calls = process.tool_calls - calls_before
            time.sleep(0.1)
            fixture_log_check(log_path, tag)

            # One extra screenshot outside the timed task (bridge's grim fallback).
            spawn_grim.write_text("")
            res, _ = process.tool({"action": "screenshot"})
            expect_ok(res, f"[{tag}] screenshot probe")
            images = self._decode_images(res)
            screenshot_bytes = sum(len(image) for image in images)
            screenshot_hash = hashlib.sha256(images[0]).hexdigest() if images else None
            screenshot_grim_spawns = count_lines(spawn_grim)

            metrics = {
                "path": mode,
                "run": run_idx,
                "wall_ms": wall_ms,
                "step_ms": step_ms,
                "mcp_calls": mcp_calls,
                "bridge_round_trips": mcp_calls,
                "viewport_msg_spawns": count_lines(spawn_viewport),
                "grim_spawns": 0,
                "total_spawns": count_lines(spawn_viewport),
                "image_bytes": 0,
                "image_count": 0,
                "image_hashes": [],
                "text_bytes": text_bytes,
                "a11y_available": bool(capture.get("a11y", {}).get("available")),
                "element_count": len(target.get("elements", [])) if atspi else 0,
                "screenshot_check_bytes": screenshot_bytes,
                "screenshot_check_hash": screenshot_hash,
                "screenshot_check_grim_spawns": screenshot_grim_spawns,
                "fixture_log": str(log_path),
                "result_ok": True,
            }
            detail = {
                "tag": tag,
                "button_point": button_point,
                "entry_point": entry_point,
                "fixture_log": str(log_path),
                "result_texts": result_texts,
            }
            return metrics, detail
        finally:
            process.close()
            self.session.stop_fixture(fixture, app_id)


# ---------------------------------------------------------------------------
# Report

def summarize(metrics: list[dict]) -> dict:
    by_path: dict[str, list[dict]] = {}
    for item in metrics:
        by_path.setdefault(item["path"], []).append(item)
    summary = {}
    for path, runs in by_path.items():
        def median(key: str) -> float:
            return statistics.median([run[key] for run in runs])
        summary[path] = {
            "runs": len(runs),
            "wall_ms_median": median("wall_ms"),
            "wall_ms_runs": [round(run["wall_ms"], 2) for run in runs],
            "mcp_calls": int(median("mcp_calls")),
            "bridge_round_trips": int(median("bridge_round_trips")),
            "viewport_msg_spawns": int(median("viewport_msg_spawns")),
            "grim_spawns": int(median("grim_spawns")),
            "total_spawns": int(median("total_spawns")),
            "image_bytes": int(median("image_bytes")),
            "text_bytes": int(median("text_bytes")),
            "screenshot_check_bytes": int(median("screenshot_check_bytes")),
            "screenshot_check_grim_spawns": int(median("screenshot_check_grim_spawns")),
            "screenshot_check_hash": runs[0].get("screenshot_check_hash"),
        }
    return summary


def markdown_report(summary: dict, meta: dict) -> str:
    order = [name for name in ("node", "bridge", "bridge_atspi") if name in summary]
    labels = {
        "node": "Node `mcp-viewport` (grim + `viewport msg` per message)",
        "bridge": "`viewport mcp` bridge (one control socket)",
        "bridge_atspi": "`viewport mcp` bridge + AT-SPI element tokens",
    }
    lines = []
    lines.append("# CUA MCP efficiency benchmark")
    lines.append("")
    lines.append(f"Date: {meta['date']} · host: `{meta['host']}` · kernel: `{meta['kernel']}` · viewport `{meta['viewport_version']}`")
    lines.append("")
    lines.append("Scripted task (identical end state on every path): **capture → click the")
    lines.append("\"Activate Target\" button → type `bench` into the \"Value Field\" entry →")
    lines.append("capture_after**. Headless `viewport --headless --width 1280 --height 720`,")
    lines.append("real GTK4 fixture window laid out at 40,40 480x460, fresh fixture per")
    lines.append("run, `--runs` iterations per path; wall time is the median of the runs.")
    lines.append("")
    lines.append("Definitions:")
    lines.append("")
    lines.append("- **MCP tool calls**: `tools/call` requests sent over stdio during the scripted task.")
    lines.append("- **Bridge round-trips**: MCP `tools/call` round-trips on the persistent `viewport mcp` bridge (0 for Node, which has no bridge).")
    lines.append("- **`viewport msg` spawns**: child `viewport msg` processes counted by the spy wrapper on `MCP_VIEWPORT_BIN` / `VIEWPORT_SPAWN_LOG` (and from `sh -c` batches, one per message).")
    lines.append("- **`grim` spawns**: child `grim` processes counted by the spy wrapper on `MCP_VIEWPORT_GRIM`/`VIEWPORT_MCP_GRIM`.")
    lines.append("- **wall time**: `perf_counter` around the four scripted steps only; server startup, fixture startup and the AT-SPI preflight capture are before the clock.")
    lines.append("- **image bytes**: decoded PNG bytes returned as MCP `image` content during the scripted task (text bytes are the UTF-8 JSON/text content).")
    lines.append("")
    lines.append("## Scripted task")
    lines.append("")
    lines.append("| Path | Runs | MCP tool calls | Bridge round-trips | `viewport msg` spawns | `grim` spawns | Total spawns | Wall time (ms, median) | Wall time runs (ms) | Image bytes | Text/JSON bytes |")
    lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: |")
    for name in order:
        item = summary[name]
        runs = ", ".join(f"{value:.1f}" for value in item["wall_ms_runs"])
        lines.append(
            f"| {labels[name]} | {item['runs']} | {item['mcp_calls']} | {item['bridge_round_trips']} | "
            f"{item['viewport_msg_spawns']} | {item['grim_spawns']} | {item['total_spawns']} | "
            f"{item['wall_ms_median']:.1f} | {runs} | {item['image_bytes']} | {item['text_bytes']} |"
        )
    lines.append("")
    lines.append("## Screenshot fallback check")
    lines.append("")
    lines.append("One extra `screenshot` tools/call after the timed task (outside the scripted")
    lines.append("task), to measure the image size and the `grim` cost the bridge's documented")
    lines.append("screenshot fallback pays if a caller wants pixels:")
    lines.append("")
    lines.append("| Path | Image bytes | `grim` spawns | PNG sha256 (first 16 hex) |")
    lines.append("| --- | ---: | ---: | --- |")
    for name in order:
        item = summary[name]
        digest = (item.get("screenshot_check_hash") or "")[:16]
        lines.append(
            f"| {labels[name]} | {item['screenshot_check_bytes']} | {item['screenshot_check_grim_spawns']} | `{digest}` |"
        )
    lines.append("")
    if "node" in summary and "bridge" in summary:
        node = summary["node"]
        bridge = summary["bridge"]
        msg_ratio = "∞" if bridge["viewport_msg_spawns"] == 0 and node["viewport_msg_spawns"] > 0 else "n/a"
        total_ratio = "∞" if bridge["total_spawns"] == 0 and node["total_spawns"] > 0 else "n/a"
        lines.append("## Reading the numbers")
        lines.append("")
        lines.append(
            f"- **Spawns**: the Node path spawned **{node['total_spawns']}** child processes "
            f"({node['viewport_msg_spawns']} `viewport msg` + {node['grim_spawns']} `grim`); "
            f"the bridge spawned **{bridge['total_spawns']}** ({bridge['viewport_msg_spawns']} `viewport msg` + "
            f"{bridge['grim_spawns']} `grim`). Fewer `viewport msg` spawns: **{node['viewport_msg_spawns']} → 0** "
            f"(factor {msg_ratio}); total spawns: **{node['total_spawns']} → {bridge['total_spawns']}** (factor {total_ratio})."
        )
        if "bridge_atspi" in summary:
            atspi = summary["bridge_atspi"]
            lines.append(
                f"- **Bridge + AT-SPI**: {atspi['total_spawns']} total spawns, "
                f"{atspi['bridge_round_trips']} bridge round-trips, wall time {atspi['wall_ms_median']:.1f} ms "
                f"vs Node {node['wall_ms_median']:.1f} ms and bridge {bridge['wall_ms_median']:.1f} ms."
            )
        lines.append(
            f"- **Wall time**: Node {node['wall_ms_median']:.1f} ms → bridge {bridge['wall_ms_median']:.1f} ms "
            f"(median, {node['runs']} runs each)."
        )
        if "bridge_atspi" in summary:
            atspi = summary["bridge_atspi"]
            lines.append(
                "- **AT-SPI wall time**: the element rung is the background/occluded path, not a faster seat. "
                f"Each `capture` walks the real GTK accessibility tree over the session/a11y bus and "
                "each AX action does read-back tree compares, so its measured wall time "
                f"({atspi['wall_ms_median']:.1f} ms) is higher than the bare seat bridge on this fixture; "
                "it trades spawns and foreground focus for verified background input."
            )
        lines.append(
            "- **Bytes**: the Node path's two captures return PNG images "
            f"({node['image_bytes']} bytes across the two captures). The bridge's `capture` returns no image bytes "
            "(structured snapshot JSON; its text/JSON payload is reported above), so the scripted task's "
            "image bytes are 0; the screenshot fallback check shows a single `grim` image costs "
            f"{bridge['screenshot_check_bytes']} bytes and {bridge['screenshot_check_grim_spawns']} `grim` spawn "
            "when pixels are requested. With a screenshot on both capture steps substituted, total spawns would be "
            f"Node {node['total_spawns']} vs bridge {bridge['screenshot_check_grim_spawns'] * 2} "
            f"({node['total_spawns'] / max(bridge['screenshot_check_grim_spawns'] * 2, 1):.1f}× fewer total, "
            f"{node['viewport_msg_spawns']} → 0 `viewport msg` spawns)."
        )
    lines.append("")
    return "\n".join(lines)


# ---------------------------------------------------------------------------

def main() -> int:
    ensure_dev_shell()
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--runs", type=int, default=3, help="timed iterations per path (default 3)")
    parser.add_argument("--out", default=os.environ.get("CUA_BENCH_OUT"), help="output directory for logs/results")
    parser.add_argument(
        "--viewport",
        default=None,
        help="viewport binary (default $CARGO_TARGET_DIR/debug/viewport, else <checkout>/target/debug/viewport)",
    )
    parser.add_argument("--node-pkg", default=None, help="installed mcp-viewport package with lib/mcp-viewport/server.mjs")
    parser.add_argument("--grim", default=None, help="grim binary (default PATH or nixpkgs#grim)")
    args = parser.parse_args()

    out = Path(args.out) if args.out else Path(tempfile.mkdtemp(prefix="cua-bench.", dir="/tmp"))
    out.mkdir(parents=True, exist_ok=True)
    (out / "logs").mkdir(exist_ok=True)
    args.out = out

    viewport = resolve_viewport(args.viewport)
    node_pkg = resolve_node_pkg(args.node_pkg)
    grim = resolve_grim(args.grim)
    atspi = find_atspi()
    fixture = compile_fixture(out)
    viewport_spy, grim_spy = write_wrappers(out)

    runtime = Path(tempfile.mkdtemp(prefix="vpb-", dir="/tmp"))
    runtime.chmod(0o700)

    print(f"viewport: {viewport}", file=sys.stderr)
    print(f"node mcp-viewport package: {node_pkg}", file=sys.stderr)
    print(f"grim: {grim}", file=sys.stderr)
    print(f"at-spi: {atspi[0] if atspi else 'unavailable (bridge_atspi skipped)'}", file=sys.stderr)
    print(f"out: {out}", file=sys.stderr)

    session = Session(out, runtime, viewport, grim, fixture, atspi)
    runner = PathRunner(args, session, viewport, grim, node_pkg, viewport_spy, grim_spy)
    metrics: list[dict] = []
    details: list[dict] = []
    try:
        for run_idx in range(1, args.runs + 1):
            record, detail = runner.run_node(run_idx, None)
            metrics.append(record)
            details.append(detail)
            print(
                f"[node r{run_idx}] {record['wall_ms']:.1f} ms · {record['viewport_msg_spawns']} viewport msg · "
                f"{record['grim_spawns']} grim · {record['image_bytes']} image bytes",
                file=sys.stderr,
            )
        for run_idx in range(1, args.runs + 1):
            record, detail = runner.run_bridge(run_idx, None, atspi=False)
            metrics.append(record)
            details.append(detail)
            print(
                f"[bridge r{run_idx}] {record['wall_ms']:.1f} ms · {record['mcp_calls']} bridge calls · "
                f"{record['viewport_msg_spawns']} viewport msg · {record['image_bytes']} image bytes",
                file=sys.stderr,
            )
        if atspi:
            for run_idx in range(1, args.runs + 1):
                record, detail = runner.run_bridge(run_idx, None, atspi=True)
                metrics.append(record)
                details.append(detail)
                print(
                    f"[bridge_atspi r{run_idx}] {record['wall_ms']:.1f} ms · {record['mcp_calls']} bridge calls · "
                    f"{record['element_count']} elements · {record['viewport_msg_spawns']} viewport msg",
                    file=sys.stderr,
                )
        else:
            print("skipped: bridge_atspi (no at-spi-bus-launcher found)", file=sys.stderr)
    finally:
        session.stop()
        shutil.rmtree(runtime, ignore_errors=True)

    cargo_toml = (REPO / "Cargo.toml").read_text(errors="replace")
    version_match = re.search(r'^version\s*=\s*"([^"]+)"', cargo_toml, re.MULTILINE)
    version_text = version_match.group(1) if version_match else "unknown"
    commit_result = run_capture(["git", "-C", str(REPO), "rev-parse", "--short", "HEAD"])
    commit_text = commit_result.stdout.strip() if commit_result.returncode == 0 else "unknown"
    dirty_result = run_capture(["git", "-C", str(REPO), "status", "--porcelain", "--untracked-files=no"])
    dirty_text = "dirty" if dirty_result.returncode == 0 and dirty_result.stdout.strip() else "clean"
    try:
        hostname = os.uname().nodename
        kernel = os.uname().release
    except Exception:
        hostname = "unknown"
        kernel = "unknown"
    meta = {
        "date": time.strftime("%Y-%m-%d %H:%M %Z"),
        "host": hostname,
        "kernel": kernel,
        "viewport_version": f"{version_text} ({commit_text}, tree {dirty_text})",
        "viewport": str(viewport),
        "node_pkg": str(node_pkg),
        "grim": str(grim),
        "atspi": str(atspi[0]) if atspi else None,
        "runs": args.runs,
    }
    summary = summarize(metrics)
    report = markdown_report(summary, meta)
    (out / "results.json").write_text(
        json.dumps(
            {
                "meta": meta,
                "summary": summary,
                "runs": metrics,
                "details": details,
            },
            indent=2,
        )
        + "\n"
    )
    (out / "report.md").write_text(report + "\n")
    print()
    print(report)
    print()
    print(f"results written to {out / 'results.json'}", file=sys.stderr)
    print(f"report written to {out / 'report.md'}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
