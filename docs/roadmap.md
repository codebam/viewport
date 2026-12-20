# Roadmap

This roadmap records the gaps and validation work that remain. It is not a
changelog: landed and retired entries move to the
[roadmap history](roadmap-history.md), and current behaviour is documented
with the rest of its subject.

Nothing here is a commitment to an order. The list exists so that a gap found
once is written down rather than rediscovered.

## Open items

### Multi-GPU / two-card first boot

**None of the multi-GPU path has run on two cards.** The multi-GPU path is
reasoned and unit-tested against a machine with one. The
[debugging guide](debugging.md) has the symptoms and the log lines to look
for, and whoever first boots this on a laptop with a discrete card beside an
integrated one should expect to find something; that is not pessimism, it is
what an untested path is worth.

The first boot on two cards is worth doing in this order, because each step
exercises one more of the multi-GPU rules:

1. One output on each card, a window on each. Both draw; the log names both
   devices and their renderers (`udev.rs` reports per card).
2. A client whose buffers the scanout card cannot import — a Vulkan client
   with a modifier the other card does not support, or `cross_gpu =
   "portable"` left off so the advertisement is the scanout card's own. The
   per-surface feedback line fires, then the copy: watch for the shadow
   allocation and whether it went through the GPU blit or the CPU readback
   (`cross_gpu.rs` logs which). The window draws on the foreign screen.
3. Drag that window between the two screens, and resize it while it spans
   neither cleanly. The shadow cache is per source buffer: a new buffer is a
   new copy, a kept one is not copied again.
4. Screencopy and a portal share of the foreign screen — the capture path
   reads the same shadow the scanout shows.
5. Unplug one card's monitor (or disable the output) with windows on it, and
   plug it back. `on_gpu_removed`/`on_gpu_added` and the lease fallback are
   the paths a hotplug exercises; the windows should land on the surviving
   screen and come back.

What a failure looks like is in the [debugging guide](debugging.md): a hole
where a window should be, one log line naming the format, the modifier and the
cards, or a surface dropped from a screen. Record which of the five steps
reached which line — that is the difference between "the copy works" and "the
copy works on this pair of drivers".

### Deferred findings from the 2026-12-19 pass

The [2026-12-19 audit](audit-2026-12-19.md#deferred-not-covered) explicitly
left these items open:

- **`W1E-02` — CEF setup failures.** Setting up and exercising that backend
  still needs `CEF_PATH`; the CEF lockfile update is not a CEF runtime test.
- **`W1C-06..07` — theoretical multi-GPU findings.** These were not greenlit
  without a reproduction. The cache and render-pass optimizations do not
  substitute for the real two-card run above.
- **`W1C-12` — Smithay fork `DrmLeaseState::drop`.** The remaining fork-side
  drop/global-withdrawal question stays open. The rebase and the new optional
  lease-handler interface do not answer it.
- **`F7` — Servo compile policy.** No policy or build conversion was made;
  embedded Servo remains excluded from the root workspace and was not
  compiled for the audit's ordering changes.
- **`F11..F16` — additional integration and harness tests.** These proposed
  new tests remain follow-up work rather than implied existing coverage.
- **Minor cleanups.** The optional `FadeSnapshot::popups` → `Arc` allocation
  cleanup in `fade.rs`, and the stale pre-unmap configure handling at
  `tests/paint-client.c:349-353`, remain open.

No other open roadmap items are currently known.

## Not runtime-settable

What has no setter yet, and why:

* **Startup-only by design.** `url`, `url_span`, `shell_backend` and its
  fallback, `env`, `gpu`, `pixel_format`, `cross_gpu` and `startup` are read
  before backends open and before anything is spawned (`main.rs`, before
  the backend choice; re-read only by `reload`) — a runtime setter could not
  move the session onto another card or shell without a restart, and a typo
  arriving over the socket would be a worse failure than one in the file.
  They stay on the file, and on `reload` where the file re-read already
  applies them.

* **Carried by the file's own format, not by a message.** `binds` and
  `binds_override` (the keymap is a list the config event already replays in
  full — `config` in `docs/ipc.md` — so a setter would be a second writer of
  the same list), `gestures` and `drag_threshold` (seat behaviour the file
  sets at startup and no settings panel has asked to move at runtime).

* **Per-output where the message is per-session.** `adaptive_sync` and
  `vt_switching` are per-output toggles, and what already moves them is the
  per-output `output.configure` request, so a session-wide setter would
  either lie or fight it.

* **Blocks the file owns with the compositor acting only on the result.**
  `render` (which backend draws; a file key), `xwayland` (the X server
  flags), `outputs` (the startup layout), `terminal`, `menu` and
  `background_terminal` (commands the shell substitutes verbatim),
  `timeout_ms` (a deadline the callers of the socket read once), and
  `widget_extensions` (sent to the shell with the `config` event rather
  than stored as state to change).

## Deliberately not planned

A file chooser stays with the GTK backend. `viewport-portals.conf` already
sends everything this compositor does not name there, and a file dialog is a
toolkit's job: drawing one here would mean a second file manager to maintain
and no application would be better off for it.

`xdg-toplevel-drag-v1`, `wlr-export-dmabuf-v1` and `ext-transient-seat-v1` are
absent by decision, and the decisions — with what would have to change for
each to come back — are recorded in `docs/protocols.md` rather than here.
Those are answers, not gaps.

## Retired entries

Landed and retired entries are archived so this roadmap lists only what is
left.

| Archive | Contents |
| --- | --- |
| [Retired / completed roadmap entries](roadmap-history.md) | The landed entries, implementation notes and documentation index formerly kept on this page. |
