<p align="center">
  <img src="docs/img/logo.svg" width="120" alt="Viewport" />
</p>

# Viewport

A Wayland compositor written in Rust whose entire shell — wallpaper, status
bar, window frames, titlebars, launcher, lock screen and settings panel — is a
web page, composited zero-copy alongside native Wayland and XWayland clients.

[Smithay](https://github.com/Smithay/smithay) handles DRM/KMS, input and
Wayland protocols. [`viewport-vulkan`](https://github.com/codebam/viewport-vulkan)
drives GPU compositing with HDR, real-time background blur and cross-GPU shadow
buffers (with a GLES fallback). A browser engine renders the shell to a
DMA-BUF. Neither ever hands a pixel to the CPU.

<p align="center">
  <img src="docs/img/mockup.webp" width="960" alt="Viewport running nested at 1600×1000 with btop and its web shell" />
</p>

<p align="center">
  <a href="https://pub-b1fc9705d9cd4b50885284c3ede52d27.r2.dev/viewport-demo-1080p.mp4">
    <img src="docs/img/demo-poster.jpg" width="640" alt="Viewport demo: three tiled terminals under the web shell" />
  </a>
  <br />
  <em><a href="https://pub-b1fc9705d9cd4b50885284c3ede52d27.r2.dev/viewport-demo-1080p.mp4">Watch the demo</a> (77s, no audio)</em>
</p>

Which engine renders the shell is a choice: Chromium driven as a browser this
does not link at all — the default — WebKitGTK in a process of its own as an
ordinary Wayland client, the same Blink embedded through CEF, WPE WebKit inside
the compositor, or Servo, driven as `servoshell` or embedded for anyone willing
to compile it. Only two (`wpe` and embedded `servo`) are built from source, and
the page cannot tell which one it is running under. See
[`docs/shell-backends.md`](docs/shell-backends.md).

```
        ┌───────────────────────────────────────────────────┐
        │  shell (HTML/CSS/JS, loaded from a URL)           │
        └──────────────────┬────────────────────────────────┘
                           │  DMA-BUF (Wayland client / WPE)  ▲ JSON over IPC
                           ▼                                  │ (Unix socket / WPE)
        ┌─────────────────────────────────────────────────────┴───┐
        │  viewport (Rust · Smithay · viewport-vulkan / GLES)     │
        │    shell layer      ← web shell DMA-BUF                 │
        │    Space            ← native Wayland & XWayland clients │
        │    shell.overlay    ← glass bar, menus, dialogs, OSK    │
        └──────────────────┬──────────────────────────────────────┘
                           ▼  DrmOutput / atomic KMS commit
                        DRM/KMS
```

## How it fits together

**The shell is the bottom layer — with glass overlays lifted on top.** A custom
`RenderElement` spans the entire output layout, fed by the browser engine's
DMA-BUF and drawn below every client window in `smithay::desktop::Space`.
Floating chrome — the status bar, dialogs, menus, notifications and the
on-screen keyboard — is lifted above client windows via `shell.overlay` rects,
with optional real-time background blur.

**Window placement is JavaScript's job.** The shell draws a frame with a hole
in it — a `<div class="viewport">` — measures where that hole landed on screen
with `ResizeObserver`, and sends `view.layout` rects over IPC. The compositor
places each client window there. There is no layout policy in Rust at all.

**Five layouts, starting with a tree of CSS flexboxes.** The default `tiling`
layout holds leaves in an i3-style split tree and renders them as nested CSS
flex containers, so the browser computes every rectangle and the shell only
measures the result. Splitting, moving, resizing and fullscreen restructure the
tree or adjust weights; the gap between windows is a real DOM element, so
dragging a window edge needs no compositor support at all. Alongside it ship
`scrolling` (a niri-style strip of columns), `solar`, `matrix` and `canvas`,
plus user layout, widget, wallpaper and notification extensions.

**Hit-testing falls out of the layering.** Pointer hit-testing walks lock
ownership, `Top`/`Overlay` layer-shell surfaces, `shell.overlay` rects and
`Space::element_under()`, falling back to the shell everywhere else — so "click
went to the titlebar" versus "click went to the app" needs no separate geometry
bookkeeping and cannot drift mid-animation.

**Frame pacing is real vblank.** Out-of-process shells pace on
`wl_surface::frame` callbacks; in-process WPE will not paint frame N+1 until
frame N is acknowledged from the output's DRM presentation handler.

**Explicit sync throughout.** Wayland clients use `linux-drm-syncobj-v1`, with
explicit acquire points carried into the renderer and KMS `IN_FENCE_FD` so the
GPU waits rather than stalling the compositor thread. In-process WPE attaches a
`sync_file` rendering fence to each frame, passed directly to
`renderer.wait()`.

**Custom Vulkan renderer and in-tree desktop portals.**
[`viewport-vulkan`](https://github.com/codebam/viewport-vulkan) drives DRM
scanout with dynamic rendering, 10-bit/HDR output (`wp-color-management-v1`,
`wp-color-representation-v1`), ICC display LUTs and colour cubes, nine-tap
real-time background blur (`ext-background-effect-v1` and shell glass
overlays), and per-buffer cached cross-GPU shadow buffers. The compositor also
serves `ScreenCast`, `Screenshot`, `RemoteDesktop`, `InputCapture`,
`Clipboard`, `GlobalShortcuts`, `Inhibit` and `Settings` portals in-tree
(with `libei` and per-session consent), alongside a built-in lock screen, live
settings panel and screen magnifier.

## Workspace layout

Viewport is organized as a Rust workspace (plus a standalone renderer crate):

| Crate | Licence | Role |
| --- | --- | --- |
| `crates/viewport` | GPL-3.0-or-later | Main Wayland/XWayland compositor binary (`viewport`) and IPC CLI (`viewport msg`) |
| `crates/viewport-ipc` | MIT | Wire protocol types, framing and CLI schema shared across compositor, CLI and shell bridges |
| `crates/viewport-shell-bridge` | MIT | Shared out-of-process shell host and Chrome DevTools Protocol session logic |
| `crates/viewport-web` | MIT | In-process WPE WebKit FFI shim (enabled with `--features wpe`) |
| `crates/viewport-shell-chromium` | MIT | Default shell backend driving system Chromium over CDP |
| `crates/viewport-shell-gtk` | MIT | Out-of-process WebKitGTK shell backend |
| `crates/viewport-shell-servoshell` | MIT | Out-of-process Servo shell backend driving `servoshell` |
| `crates/viewport-shell-cef` | MIT | Out-of-process embedded Blink shell backend via CEF (excluded from root workspace; requires `CEF_PATH`) |
| `crates/viewport-shell-servo` | MIT | Out-of-process embedded Servo shell backend (excluded from root workspace; compiles `servo` from source) |
| [`viewport-vulkan`](https://github.com/codebam/viewport-vulkan) | MIT | Standalone Smithay Vulkan renderer with HDR, blur, ICC colour management and explicit sync |

## Why WPEPlatform and not libwpe

For the in-process `wpe` backend: nixpkgs ships `libwpe` and `libwpe-fdo`, and
neither is a browser engine — `libWPEBackend-fdo-1.0.so` contains zero WebKit
symbols. They are the backend ABI and one implementation of it. The engine,
`libWPEWebKit`, is not packaged in nixpkgs at all, and the `webkitgtk` tarball
cannot be rebuilt with `-DPORT=WPE` because it ships the GTK port only. So the
flake builds WPE WebKit from the separate upstream `wpewebkit-2.54.2.tar.xz`.

Since we compile the engine either way, we build it with
`-DENABLE_WPE_PLATFORM=ON`. That drops `libwpe` and `libwpe-fdo` entirely and
replaces the old `wpe_view_backend` indirection with GObject subclassing:
`WPEDisplay` advertises our DRM device and formats, and `WPEView::render_buffer`
delivers each frame as a `WPEBufferDMABuf` whose fds, offsets, strides and
modifier map field-for-field onto Smithay's `Dmabuf`.

The legacy path would have meant standing up our own EGL display on a `gbm`
device and pulling fds out with `EGL_MESA_image_dma_buf_export` — several
hundred lines of glue to arrive at the same DMA-BUF.

## Run it

```sh
nix run github:codebam/viewport
```

That is the whole thing: a compositor and a desktop, from a flake, with no
WebKit compiled anywhere. It nests inside the session you are already in when
there is one and takes the DRM device on a TTY when there is not, so trying it
from a terminal costs a window rather than the machine. `Mod4+Shift+e` quits,
and `-- --exit-after 30` gives it a deadline in case that is the thing that is
broken.

The same binary is the client for its own control socket, so a running session
can be driven from a terminal without anything else installed:

```sh
viewport msg -t view.focus --id 12
viewport msg -t output.query --pretty
viewport msg -t subscribe view.focused    # follow events until ^C
viewport msg -t quit                      # from a second TTY, when the first is stuck
viewport msg --help                       # every message and its fields
```

Every message in [`docs/ipc.md`](docs/ipc.md) can be sent this way, under its
wire name.

The default package drives nixpkgs' Chromium as a child process: nothing in
that closure builds or links an engine, so the engine tracks every security
update nixpkgs ships. It paints at 0.261% of a core per frame against `cef`'s
0.230 and `webkitgtk`'s 0.240, at the same rate. `.#cef` embeds the same Blink
and is the cheapest per painted frame, its crate pinned to nixpkgs'
`cef-binary` line; it costs about 145 MB more resident than `.#webkitgtk`, the
whole of the argument for that one on a machine short of memory rather than
CPU. `.#servoshell` is the lightest desktop measured and the slowest to paint —
14 frames a second against 43 to 48 — so it is one to ask for by name. See
[`docs/benchmarks.md`](docs/benchmarks.md).

## Build

```sh
nix build github:codebam/viewport        # the default, above — chromium
nix build github:codebam/viewport#wpe    # in-process; builds WebKit
nix build github:codebam/viewport#chromium
nix build github:codebam/viewport#cef
nix build github:codebam/viewport#webkitgtk
nix build github:codebam/viewport#servoshell
```

The package attributes are named for the engine that draws the shell — `.#wpe`,
`.#webkitgtk`, `.#chromium`, `.#cef`, `.#servoshell` — because that is the only
thing that differs between them. There is no `.#servo`: the embedded Servo
shell is a Cargo dependency on the engine's source, so it is built by hand
rather than packaged. See [`docs/shell-backends.md`](docs/shell-backends.md).

Or to work in the tree:

```sh
nix develop .#rust   # the Rust toolchain and the test suite's dependencies
cargo test --workspace
cargo build --bin viewport --bin viewport-shell-gtk
scripts/integration.sh target/debug/viewport   # real Wayland clients, headless
```

`.#rust` deliberately carries no WPE WebKit: the in-process web engine is
behind the non-default `wpe` feature, so the tests do not need it and the
engine is not linked into what they run. `nix develop` on its own is the fuller
workstation shell — debugger, test clients, and the CEF and WebKitGTK engines,
all of which substitute from cache.nixos.org.

No engine there is WPE WebKit either. That one is a full WebKit build — hours,
and tens of gigabytes — and nothing substitutes it, because `wpewebkit` is not
in nixpkgs, so it sits behind a shell of its own:

```sh
nix develop .#wpe    # the workstation shell plus the WPE engine
```

```sh
nix build .#wpewebkit   # do this once, deliberately, before anything else
```

That build is the whole reason there are other backends at all, and the reason
none of them is `wpe`. `.#webkitgtk` runs the same shell against nixpkgs'
prebuilt WebKitGTK — the same WebKit version, a different port, out of process
— and substitutes from cache.nixos.org like anything else, as do `.#cef`,
`.#servoshell` and the default `.#chromium`.

Run nested inside an existing compositor against a shell you are editing:

```sh
cargo run --bin viewport -- --url http://localhost:3000
```

`--url` on a session with more than one monitor puts that page on the first
screen and the bundled desktop on the rest. `--url-span` puts it back across
every screen, which is what a shell being developed wants — see
[`docs/configuration.md`](docs/configuration.md).

On a TTY (with `XDG_VTNR` set, or with `--drm` explicitly) it takes the DRM
session directly via `seatd` or `logind`.

### Checks before a commit

The checks run in two places, and neither is a superset of the other.

`.github/workflows/ci.yml` runs on every push and pull request: `shell` for the
layout engine under Node plus version and vendored-asset checks, `rust` for
`cargo fmt`, `cargo deny`, `cargo clippy`, unit tests, the Wayland integration
suite and packaged `.#chromium`, `.#webkitgtk` and `.#servoshell` builds,
`excluded-crates` for dependency advisories and the standalone CEF shell build,
and `asan` for the Rust suite under AddressSanitizer. What CI cannot run is
anything that needs WPE WebKit —
four hours on a hosted runner against a build tree larger than the disk — so
`--features wpe` is checked by the pre-commit hook below.

The hook is the other half, and has to be enabled once per clone:

```sh
git config core.hooksPath .githooks
```

After that `git commit` runs, against the staged changes only:

- `scripts/check-versions.sh` whenever versioned manifests or code are staged;
- `scripts/vendor-shell-deps.sh --check` and the Node layout tests for all five
  layouts plus the kiosk example, if anything under `data/shell`,
  `examples/kiosk` or the JS tests is staged;
- `cargo deny check`, `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo test --workspace`, if anything under `crates/`, `Cargo.toml`,
  `Cargo.lock`, `deny.toml` or `flake.nix` is staged;
- and a `cargo check` of *both* halves of the `wpe` feature (using an Arch
  container with prebuilt `wpewebkit`, or falling back to `nix develop .#wpe`),
  because a `#[cfg(feature = "wpe")]` on the wrong item compiles cleanly in
  whichever configuration you happen to test and breaks the other.

Staging nothing it can break — a PKGBUILD, a document — runs nothing.

`git commit --no-verify` skips it. The hook builds into `target/pre-commit`
rather than `target`, so it cannot replace a `target/release/viewport` built
with `--features wpe` with one built without: that swap is silent, and what it
produces is a session that comes up grey with nothing in the log to say why.

## Documentation

The reference material lives in `docs/`:

| | |
| --- | --- |
| [`docs/why-web-shell.md`](docs/why-web-shell.md) | why the desktop chrome is a web page, what the browser does and does not own, the engine choices, and answers to the "CSS over IPC?" objection |
| [`docs/configuration.md`](docs/configuration.md) | the three config tiers, the command-line flags, the default keybindings, dark mode and the portal, media keys, window rules, and the five layout models |
| [`docs/shell-extensions.md`](docs/shell-extensions.md) | user shell extensions, slot mounting (`bar-left`, `bar-center`, `bar-right`, `desktop`, `overlay`), read-only state subscriptions and live hot-reload |
| [`docs/layout-extension.md`](docs/layout-extension.md) | the contract a custom layout implements — what it must plan, render and clear, what it may not transform, and how session restore works |
| [`docs/custom-widgets.md`](docs/custom-widgets.md) | the contract a custom bar widget implements — how a local script registers one, what the shell hands it, when each callback runs, and how the manifest places it on the bar |
| [`docs/wallpaper-extension.md`](docs/wallpaper-extension.md) | user wallpaper extensions, per-output wallpapers and OLED panel-drive protection |
| [`docs/notification-extension.md`](docs/notification-extension.md) | user notification extensions that draw or filter notification popups |
| [`docs/solar.md`](docs/solar.md), [`docs/matrix.md`](docs/matrix.md), [`docs/canvas.md`](docs/canvas.md) | the three arithmetic layout models beside `tiling` and `scrolling` |
| [`docs/ipc.md`](docs/ipc.md) | both transports and every message in each direction, what a shell has to do to place a window, and how the layout is remembered across a restart — plus the overview, logging and shell tests |
| [`docs/protocols.md`](docs/protocols.md) | HDR, background effects, portals (`ScreenCast`, `RemoteDesktop`, `InputCapture`, `Clipboard`, `GlobalShortcuts`, `Inhibit`, `Settings`), notifications, tablets, idle and locking, and what is verified on real hardware |
| [`docs/debugging.md`](docs/debugging.md) | screenshotting the session from inside it, pointer capture, XWayland, and what happens when the shell stops answering |
| [`docs/shell-backends.md`](docs/shell-backends.md) | the six engines the shell can be drawn by — Chromium driven, WebKitGTK, CEF, WPE, Servo driven, Servo embedded — what changes between them and what does not, and how to run the shell process by hand against a live session |
| [`docs/benchmarks.md`](docs/benchmarks.md) | Viewport measured against sway and niri on real scanout — frame rate, CPU per frame, memory, and the second monitor while the first is saturated |
| [`docs/roadmap.md`](docs/roadmap.md) | what is still missing — the multi-GPU path's two-card run, the settings that are file-only by design rather than by a missing setter, and why each open item belongs in-tree |
| [`docs/stability.md`](docs/stability.md) | what a version number promises — the covered surfaces (IPC, config, extension contracts, CLI, module, packages), the additive-evolution rules, the backend tiers, and what 1.0.0 commits to |
| [`docs/glossary.md`](docs/glossary.md) | short definitions of Viewport-specific terms across the compositor and IPC docs — `Space`, output, view, shell, layout, workspace, WPEPlatform and more |
| [`docs/RUST-REWRITE.md`](docs/RUST-REWRITE.md) | architecture notes and parity history from the rewrite off the original C/wlroots prototype onto Rust and Smithay |

Two shells ship with it, at opposite ends of the same protocol:

| | |
| --- | --- |
| [`data/shell/`](data/shell/shell.md) | the reference desktop — five layouts (`tiling`, `scrolling`, `solar`, `matrix`, `canvas`), workspaces, overview, status bar, launcher, notification centre, clipboard history, Wi-Fi/Bluetooth pickers, settings panel, on-screen keyboard, lock screen and user extensions |
| [`examples/kiosk/`](examples/kiosk/README.md) | one application fullscreen and nothing else, in about two hundred lines, with a config that locks the machine down and a frank account of what that does not achieve |

## Installing

On Arch or CachyOS, `packaging/aur/` has six PKGBUILDs — three engines
(`viewport-wpe`, `viewport-webkitgtk`, `viewport-chromium`), each with a
release package and a `-git` package following `main`. Every dependency is
already packaged there, including `wpewebkit` built with the WPE platform API,
which is the one that would otherwise mean compiling a browser engine, so each
builds in about a minute:

```sh
cd packaging/aur/viewport-wpe && makepkg -si
```

They all install a binary called `viewport` and conflict with each other: a
system takes one. `./packaging/build-in-container.sh wpe` builds any of them on
a machine that is not Arch, which is how they are tested here, and
`./scripts/arch-vm.sh --variant wpe` installs the result into a throwaway Arch
guest and boots the desktop in it.

The `cef` backend is not packaged for Arch. CEF is a prebuilt binary bundle,
the only Arch package of it is `cef-minimal` in the AUR, and that is CEF 121
against the 151 this tree needs. `chromium` gives Arch the same engine with
nothing outside the repositories.

An installed copy needs no arguments: it ships its own shell and defaults to
it, and a `wayland-sessions` entry means a display manager will offer it as
something to log into.

On NixOS, `flake.nix` provides packages, dev shells and two modules, and
`programs.viewport.shellBackend` picks which engine the session is installed
with:

```nix
programs.viewport = {
  enable = true;
  shellBackend = "chromium";   # the default; also "webkitgtk", "cef",
                               # "wpe" or "servoshell"
};
```

`programs.viewport.chromiumBinary` names the browser the `chromium` backend
drives — nixpkgs' `chromium` by default, and any other Chromium-family browser
by path, Google Chrome included: same Blink, same DevTools protocol.
`userConfig = true` leaves the bootstrap config to the user's
`~/.config/viewport/config.json` instead of generating one from the module's
options — the mode for a config a home-manager `xdg.configFile` writes.

## Licence

Split, and deliberately. `crates/viewport` is **GPL-3.0-or-later**, because
compositor internals with the most prior art — `color-management-v1`,
`wlr-output-management` — are GPL, and being able to adapt niri's rather than
work from the bare XML is worth real weeks.

Everything else is **MIT**: `crates/viewport-ipc`, `crates/viewport-web`,
`crates/viewport-shell-bridge`, all out-of-process shell crates
(`viewport-shell-chromium`, `viewport-shell-gtk`, `viewport-shell-servoshell`,
`viewport-shell-cef`, `viewport-shell-servo`), `data/shell/` and the standalone
[`viewport-vulkan`](https://github.com/codebam/viewport-vulkan) renderer. The
protocol crate stays reusable by anyone writing an alternative shell, the
renderer stays usable by other Smithay compositors, and the DMA-BUF
`RenderingContext` in `viewport-web` can be upstreamed to Servo, which is
MPL-2.0 and cannot absorb GPL-3.0 code.

The cost is a one-way valve: nothing in `crates/viewport` can go back into
MIT-licensed crates or upstream Smithay. `docs/RUST-REWRITE.md` has the
reasoning in full.

WPE WebKit and GLib are LGPL-2.1+ and dynamically linked, which imposes no
licence condition on this code.
