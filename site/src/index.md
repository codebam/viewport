---
layout: home

hero:
  name: Viewport
  text: A Wayland compositor whose shell is a web page
  tagline: Written in Rust with Smithay and viewport-vulkan. Wallpaper, bar, window frames, launcher, lock screen and settings panel — composited zero-copy alongside native Wayland and XWayland clients.
  image:
    src: /img/logo.svg
    alt: Viewport
  actions:
    - theme: brand
      text: Get Started
      link: /getting-started
    - theme: alt
      text: Why a Web Shell?
      link: /docs/why-web-shell
    - theme: alt
      text: GitHub
      link: https://github.com/codebam/viewport

features:
  - title: Zero-Copy Web Shell
    details: A browser engine — Chromium, WebKitGTK, CEF, WPE WebKit, or Servo — renders the desktop shell to a DMA-BUF. Neither the browser nor the compositor ever hands a pixel to the CPU.
    link: /docs/shell-backends
    linkText: Compare backends
  - title: Five Layouts, Zero Rust Layout Policy
    details: The shell lays out .viewport holes with CSS flexbox, measures them with ResizeObserver, and sends rects over IPC. Ships with tiling, scrolling, solar, matrix and canvas layouts.
    link: /docs/configuration
    linkText: Explore layouts
  - title: Custom Vulkan Renderer & HDR
    details: Powered by viewport-vulkan with 10-bit/HDR output, ICC display LUTs, nine-tap real-time background blur for glass overlays, explicit sync (linux-drm-syncobj-v1), and cross-GPU shadow buffers.
    link: /docs/protocols
    linkText: Protocols & hardware
  - title: In-Tree Desktop Portals
    details: Serves ScreenCast, Screenshot, RemoteDesktop, InputCapture, Clipboard, GlobalShortcuts, Inhibit and Settings portals in-tree with libei and per-session consent.
    link: /docs/protocols
    linkText: Portal details
  - title: Extensible with Live Hot-Reload
    details: Mount custom bar widgets, user layouts, wallpapers and notification popups as plain local scripts — with read-only state subscriptions and live reload.
    link: /docs/shell-extensions
    linkText: Write an extension
  - title: Scriptable IPC & CLI
    details: Every action and event is exposed over a JSON control socket and driven directly via viewport msg — or build your own shell from scratch against the documented protocol.
    link: /docs/ipc
    linkText: Read IPC reference
---

<div class="vp-showcase">
  <div class="vp-showcase-frame">
    <img
      src="/img/mockup.webp"
      alt="Viewport running nested at 1600×1000 with btop and its web shell"
    />
    <div class="vp-showcase-caption">
      <span>Viewport running nested at 1600×1000 with <code>btop</code> and the reference web shell.</span>
      <a
        href="https://pub-b1fc9705d9cd4b50885284c3ede52d27.r2.dev/viewport-demo-1080p.mp4"
        target="_blank"
        rel="noreferrer"
      >
        Watch the 1080p demo (77s) →
      </a>
    </div>
  </div>
</div>

<div class="vp-quickstart">
  <div class="vp-quickstart-grid">
    <div class="vp-quickstart-card">
      <h3>Try it with Nix</h3>
      <p>Nests inside your existing compositor or takes DRM/KMS directly on a TTY. Press <code>Mod4+Shift+e</code> to quit.</p>
      <pre><code>nix run github:codebam/viewport</code></pre>
    </div>
    <div class="vp-quickstart-card">
      <h3>Install on NixOS</h3>
      <p>Enable the flake module and choose your shell engine (<code>chromium</code>, <code>webkitgtk</code>, <code>cef</code>, <code>wpe</code>, or <code>servoshell</code>).</p>
      <pre><code>programs.viewport = {
  enable = true;
  shellBackend = "chromium";
};</code></pre>
    </div>
    <div class="vp-quickstart-card">
      <h3>Drive via IPC</h3>
      <p>The <code>viewport</code> binary is also its own control-socket client for scripting and inspection.</p>
      <pre><code>viewport msg -t output.query --pretty
viewport msg -t subscribe view.focused</code></pre>
    </div>
  </div>
</div>
