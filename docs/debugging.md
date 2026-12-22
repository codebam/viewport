# Debugging

## Where to look

- [Debugging from inside](#debugging-from-inside)
- [When the shell breaks](#when-the-shell-breaks)
- [A window frame with the desktop showing through it](#a-window-frame-with-the-desktop-showing-through-it)
- [A page that draws one frame and stops](#a-page-that-draws-one-frame-and-stops)
- [A page that is up and deaf](#a-page-that-is-up-and-deaf)
- [When the shell dies outright](#when-the-shell-dies-outright)
- [More than one GPU](#more-than-one-gpu)
- [A GPU that crashes and comes back](#a-gpu-that-crashes-and-comes-back)
- [A video player dying with "Invalid stride"](#a-video-player-dying-with-invalid-stride)
- [Fallback](#fallback)
- [Running it in a virtual machine](#running-it-in-a-virtual-machine)
- [Render churn, and the frame-clock throttle](#render-churn-and-the-frame-clock-throttle)
- [A terminal on an empty workspace shows nothing of what is typed](#a-terminal-on-an-empty-workspace-shows-nothing-of-what-is-typed)

## Debugging from inside

Both capture protocols are implemented — `ext-image-copy-capture-v1` and
`zwlr-screencopy-v1` — so `grim` works as an ordinary client:

```sh
grim ~/shot.png          # from a terminal inside the session
```

They are not advertised on `security-context-v1` sandbox connections. A
sandboxed application uses the desktop portal so capture has an explicit source
choice and consent.

`VIEWPORT_UNSAFE_NO_CONSENT=1` restores the headless no-UI ScreenCast fallback
for isolated tests, in debug builds only. It disables the portal's consent
guarantee, must not be set in a desktop session, and a release build refuses it
and logs the refusal (as `VIEWPORT_IPC_TRUST_EXE` does).

A headless run also plays no notification sounds. `--headless` is for tests
and CI, and on a desktop with a live PipeWire it would otherwise connect to
the host's graph and play every sound out loud; a nested or DRM session
keeps its sounds.

This is load-bearing rather than a nicety. Once the compositor is driving a TTY
there is no outer compositor to screenshot it from, so without this there is no
way to see what the desktop looks like, and debugging a *visual* shell becomes
guesswork.

Pair it with `VIEWPORT_LOG=debug`, which mirrors the page console into the
compositor log:

```
CONSOLE INFO  outputs [object Object]
CONSOLE ERROR TypeError: ...        # a shell exception, otherwise silent
```

### Pointer capture

Games need two things a desktop pointer does not provide, and they only work
together:

| Protocol | Why |
| --- | --- |
| `zwp_relative_pointer_v1` | mouselook is driven by how far the mouse moved, not where the cursor landed — an absolute position saturates at the screen edge, so a game without it can only turn so far |
| `zwp_pointer_constraints_v1` | the cursor must stop moving, so it neither escapes onto the other monitor mid-fight nor feeds the client absolute motion it is no longer expecting |

While a lock is active the compositor stops moving its cursor entirely and the
client is driven purely by deltas. Unaccelerated values are forwarded
separately so a game can apply its own sensitivity. A constraint belongs to a
surface, so it lapses when that surface loses the pointer — otherwise a game
would keep the mouse captured after you focused something else.

Nothing else in the compositor may move a captured pointer either, and that is
a rule with teeth: a lock means the client owns where the cursor is. Anything
that re-hit-tests the pointer — the shell floating something over a window, a
menu opening, a button press, the overview coming up — normally sends a motion
to the surface now under the pointer so the client sees the leave it is owed.
For a locked client that is an absolute position in its own coordinates, and a
game reads every one of those as aim. So the re-hit-test is answered without
being dispatched while the surface under the pointer holds a lock; see
`ViewportState::refresh_pointer_focus`. The symptom when this is wrong is a
camera that twitches when nothing touched the mouse: pressing Mod4 under
`bar: auto` reveals a bar, which is a `shell.overlay` change, which re-runs the
hit test. `tests/xwayland-capture-overlay.test.sh` is the guard.

This covers X11 games too. `XGrabPointer` has no direct equivalent on Wayland;
Xwayland implements it by taking out these same two protocols on the client's
behalf, so a native game and CS2 under Proton reach identical code. Xwayland's
hint and the client's own coordinates are not quite the same space when the
window carries `_GTK_FRAME_EXTENTS`: the hint is surface-local and the frame
extents sit between it and the content, which is why a hint anchored at the
content origin lands one margin right and down — measured (408, 308) for a
(400, 300) warp.

### XWayland

X11 clients are tiled like any other window. The difference is confined to
`crates/viewport/src/views.rs` (and `crates/viewport/src/handlers/xwayland.rs`):
an X11 window is not an `xdg_toplevel`, so title, class, sizing,
activation and closing go through accessors, and everything above — tiling,
workspaces, focus, the IPC view model — is unaware of which kind it has.

Three things about X11 shape that file:

- a surface exists before it has a `wl_surface`, so mapping is two-stage and
  the scene tree is built on `associate` rather than at creation;
- position and size are a single operation in absolute screen coordinates, so
  placement is repeated on every resize;
- override-redirect windows — X11 menus and tooltips — bypass the window
  manager entirely. They are never tiled and appear exactly where the client
  asks, on the overlay layer. Tiling them would break every X11 menu.

`DISPLAY` is exported the moment the X11 socket exists, not when Xwayland
reports itself ready. Starting lazily only defers *running* the server until
something connects; `ready` does not fire until that has happened, so setting
`DISPLAY` there means the first client to launch finds none — it fails, and the
second launch works because by then something else has woken Xwayland.

Override-redirect surfaces that ask for focus are given the keyboard. An X11
menu takes focus and closes when it loses it, so left unfocused it sits there
inert — the menu appears and nothing in it can be clicked. Only surfaces that
ask are given it, since a tooltip must not steal the keyboard, and focus goes
back to the previously focused window when the menu closes. They also follow
their own `set_geometry`, because a submenu moves itself beside its parent
rather than opening where it was first placed.

Xwayland starts lazily: a session that never runs an X11 client pays nothing.

Touchpad gestures are forwarded to the focused client through
`pointer-gestures-v1` by default, so pinch-to-zoom in a browser keeps working.
A gesture type and finger count named in the config belongs to the compositor
from begin through end; see `docs/configuration.md`.

Client scale is reported over both `fractional-scale-v1` and the `wl_surface`
preferred buffer scale, taken from the largest scale among the outputs in the
layout — a client renders at whatever it is told and the compositor stretches
whatever it gets, so saying nothing means everything paints at 1x and is scaled
up. Whole-number scales are rounded up, so a client that only understands those
overshoots rather than blurs.

## When the shell breaks

The entire layout lives in a web page, which is the point of this compositor
and also its one structural risk: a JavaScript error or an unreachable shell
means no window is ever placed, and the session becomes a black screen with a
working keyboard.

So placement is watched. A window that maps and is not given a rect within two
and a half seconds is laid out by a deliberately stupid built-in tiler — equal
columns across the output, ignoring workspaces and the tiling tree, since the
thing that maintains them is what stopped responding. It is not a layout anyone
would choose; it exists so a broken shell leaves a desktop usable enough to open
a terminal and fix it. The moment the shell does answer, the watchdog is
disarmed for that window, so a merely slow shell costs nothing.

## A window frame with the desktop showing through it

A window that is *there* — its frame drawn, its place in the layout taken — and
yet transparent enough to see the wallpaper through, usually until something
unrelated (holding Mod4, opening another window) forces a redraw. The frame is
the shell's: it is painted into the page and measured out, and the client is
drawn into the hole. So when the hole shows the desktop, the frame can be
perfect and the client pixels can still be missing.

Three things produce that, and the compositor heals all three and says so.

The shell fades a new window in by sending `view.opacity 0` and raising it as
the animation runs. A tween that dies — an exception in the page, a frame
callback that never comes — leaves the window at zero, and a window at zero is
drawn at zero. A visible, placed window drawn at zero for longer than any fade
takes is now drawn opaque:

```
view 42: drawn see-through — its fade left it at opacity 0 for 750ms; drawing it opaque
```

The other is the crop. A `view.layout` carries the rectangle the shell wants the
client clipped to — and an *empty* one is a crop the shell means: that is how
the scrolling layout hides a column scrolled out of its strip, so it is
honoured. What cannot be meant is a crop that has area and still does not meet
the window: the shell computes it as an intersection with the area reserved for
windows, so that can only be a disagreement between the two. The compositor
drops it and draws the window uncropped:

```
view 42: the shell clipped it to a rectangle that does not meet it (300x200 at +5000+5000 against 300x200 at +10+20); drawing it uncropped
```

Both are worth a bug report with the line in it. None should
cost more than the grace period: the healing happens on the next frame after
it, not when something else forces a redraw.

The crop line is said once per window rather than once per message, because the
shell re-sends `view.layout` on every animation frame and a window being
dragged would otherwise fill the log; a later layout that agrees arms it again,
so a recurrence is still said out loud.

All three are reproduced by `tests/see-through.test.sh` on the headless
backend — a painted window, each mechanism broken through the control socket,
and the output pixels read back. Against the tree before the healing every one
of them shows the bug (the sampled pixel goes to the background and nothing is
logged); against this one they heal and say which was which. Run it with the
other integration tests when anything touches this path.

A window that stays missing with none of those lines in the log is a different
fault: frames are not carrying it at all, rather than carrying it invisibly.
That is what the frame watchdog reports — `still not carried by any submitted
frame …` and then, if it never arrives, `giving up on a placed window …` with
the rectangle and whether it overlaps an output. A window that stays missing
with none of those lines either is being carried by frames and drawn, and is
still not visible: the three mechanisms above are the known ways, and any other
is worth a report with the log in hand.

## A page that draws one frame and stops

The symptom is a desktop that loads, appears, and then never changes again —
input still works, the compositor is not wedged, and the log says nothing. Two
things can produce it, and they are told apart from the shell process's own
Wayland traffic rather than from the compositor's log.

`VIEWPORT_SHELL_WAYLAND_DEBUG=1` sets `WAYLAND_DEBUG=1` on the shell process
only — the compositor's own client traffic, which on the nested backend is
substantial, stays out of the way. What to look for after the first
`wl_surface.commit`:

* **no `wl_callback.done`** — nothing is inviting the page to draw. It is not in
  the `Space` and not in a layer map, so every path that sends frame callbacks
  has to name it: `udev.rs` in both `on_vblank` and the render pass, `winit.rs`
  after submit, `headless.rs` on its timer, and `state.rs`'s frame clock.

* **`wl_callback.done` but no `wp_presentation_feedback.presented`** — the page
  is being invited and cannot use the invitation. GTK4 presents through Mesa's
  Vulkan WSI, which will not acquire the next swapchain image until the last one
  is reported presented, so a compositor that advertises `wp_presentation` and
  never answers freezes it on frame one. Both backends answer now; a new backend
  has to.

Neither is what a *third* cause looks like. Running the compositor from
`nix develop .#rust` puts that flake's Mesa in `__EGL_VENDOR_LIBRARY_DIRS`,
which the shell process inherits — and nixpkgs' WebKit against a different Mesa
segfaults in `driQueryOptionb` while creating its GL context, before it has
rendered anything. The window then shows GTK's empty first frame and stops. The
tell is `WebKitWebProcess` in `coredumpctl`, and the fix is to leave the system
driver in place for the child:

```sh
nix develop .#rust --command bash -c \
  'unset __EGL_VENDOR_LIBRARY_DIRS
   export LD_LIBRARY_PATH=/run/opengl-driver/lib:$LD_LIBRARY_PATH
   exec ./target/debug/viewport --url https://example.com'
```

`VIEWPORT_SHELL_RATE=1` is the quick check for all three: it logs what the shell
painted every second, including the zeroes. One frame and then `0.0 frames/s`
for ever is this section; a rate that is merely low is `docs/benchmarks.md`.

The same line now says how *evenly* as well as how fast, because a rate cannot
separate a steady 26 frames a second from a 26 that stops for 200 ms once a
second:

```
shell: 59.9 frames/s (60 in 1.00s) shell-pacing: window_ms=1000 count=60 period_ms=16.67 gap_p50_ms=16.61 gap_p95_ms=17.02 gap_max_ms=301.20 hitches=1 stalls=1
```

Everything after `shell-pacing:` is plain `key=value`, which is what
`scripts/bench-shell.py` reads. `period_ms` is the panel's refresh interval —
1/60 s when no output has reported a mode, as in a nested or headless run —
`gap_p50_ms` the typical interval between two frames, and `hitches` and
`stalls` the gaps over twice that period (never under 50 ms) and over 250 ms.
Read `gap_max_ms` first: a desktop that is keeping up has one close to
`gap_p50_ms`, and a stall of a few hundred milliseconds is the shape of "the
whole thing froze for a moment" that a frame count is by construction unable
to show. A line with a `count` and no `gap_*` keys is a second in which the
shell painted fewer than twice — an idle desk, not a hitch; `docs/benchmarks.md`
says what the columns mean on a desktop that is painting.

## A page that is up and deaf

Clicking works, the page draws, and nothing typed reaches it.

The out-of-process shell is a Wayland client, so keys reach it the way they
reach any client — `wl_keyboard.enter`, then `wl_keyboard.key` — and nothing
was sending the enter. `VIEWPORT_SHELL_WAYLAND_DEBUG=1` shows it plainly: the
shell binds the keyboard, receives `keymap`, and is never entered.

Worse than losing the keys: with no focused surface the key path decides they
belong to the shell and hands them to `shell_keyboard_key`, which posts to the
*in-process* engine and does nothing at all when there is not one. The keys
were intercepted and dropped, which is why they did not reach a window either.

The keyboard now goes to a page on its first commit if nothing else wants it,
and to whichever page is clicked. Bindings are unaffected — `match_binding`
runs before the focus is consulted, so `Mod4+Shift+E` and `Ctrl+Alt+Backspace`
work whatever holds the keyboard.

The in-process engine is the other case and must stay the way it was: it is not
a client, it has no surface to enter, and `Action::Web` is chosen *because* the
focus is empty. `focus_shell_at` returns false there and every caller falls back
to clearing the focus.

## When the shell dies outright

The watchdog above covers a shell that is slow or wrong. A different thing
happens when WebKit's web process is killed — by a crash, or by the OOM killer
— and it is worse, because it does not look like a failure at all. WebKit leaves
the view blank and stops painting, so the last frame stays on screen for ever:
the bar is still there, the wallpaper is still there, and nothing redraws and no
click does anything. On a desktop whose entire interface is that one page, that
is indistinguishable from a compositor that has hung.

The web process is not the compositor's process, so this is survivable. It just
needed someone to act on it, and nothing was listening to
`web-process-terminated`. Now the compositor is: the frames in flight are
dropped, because their buffers belonged to the process that just died, and the
page is loaded again on the next pass through the event loop. Loaded rather than
reloaded — a process that died *during* the initial load has nothing to reload,
and a shell that throws on startup is exactly the case that produces. The
`WebKitWebView` and every signal on it survive; only the process behind it is
replaced.

The last painted frame is deliberately left on screen while the reload runs. It
is the compositor's own copy rather than WebKit's memory, so keeping it is safe,
and a transient crash then costs a second of a stale bar instead of a black
screen. It is dropped only when recovery is abandoned, where a frozen picture
would be a lie about the state of the desktop.

Five restarts inside a minute is the budget, and both halves of that are load-
bearing. A plain restart limit is wrong in either direction: a machine up for a
week that has crashed five times over that week is healthy, and one that crashes
five times in five seconds is a page that cannot load and must not be retried
for ever — each attempt spawns a process. The window is what tells the two
apart. When it is used up the compositor stops trying and says so; the desktop
is gone either way, and what stopping preserves is a machine that can still be
logged into and read the log.

A termination the API asked for is not a crash and is not restarted. Something
wanted that process gone, and reloading would fight it.

The restarted page knows nothing — it has painted nothing, said nothing, and has
no idea what the layout is. Everything the compositor derived from the old one
goes with it, including the recorded size, so the new process is told how big it
is; WebKit paints nothing into a view of no size, and a shell that is never told
would load and then sit there. The window list is rebuilt by the shell itself
through `view.query`, which is the same path a manual reload already used.

## More than one GPU

Every GPU on the seat is opened, and each drives the connectors wired to it —
so a monitor on the second card lights up rather than not existing. Each has its
own renderer and its own output manager, and draws its own outputs: a buffer is
only cheap on the device that allocated it, so the alternative is drawing
everything on the primary and copying each frame across PCIe.

The cost of that choice is that a client buffer allocated against the primary
has to be importable by the secondary, which is what a shared modifier is for.
Where it cannot be, the buffer is copied through a card that can import it
(`crates/viewport/src/cross_gpu.rs`) and the copy is shown; if even the copy
cannot be made, that surface does not appear on that screen — the session
carries on. A GPU that cannot be opened at all is skipped with a warning, on the
same reasoning: one card failing is a monitor that stays dark, and refusing to
start is every monitor dark.

### A window missing from one monitor and not the other

That is what a buffer the scanout card cannot read looks like from the desk
when the copy failed too, and it is the one multi-GPU symptom nobody would
connect to a buffer modifier. The compositor says it out loud, once per
format, modifier and card — first when the split import is noticed:

```
a client buffer (Argb8888, modifier 0x100000000000006) imports on gpu [0] and not on
gpu [1]; the screens on the cards that refused it will show a copy, which costs a
blit per buffer. Set cross_gpu = "portable" to advertise only what every card can read
```

and then, only if no copy path worked:

```
a client buffer (Argb8888, modifier 0x100000000000006) imports on no helper card either,
or no copy path between the cards works; it stays missing from gpu 1's screens. ...
```

Once per case, not once per frame — one line like that is a condition that will
hold for as long as the client keeps allocating that way, not one bad frame.
A successful copy logs at debug level (`cross-GPU copy:`), naming the helper
and the scanout card.

`cross_gpu = "portable"` in the config file (or `--cross-gpu portable`) narrows
the *default* advertisement to the formats every card can import, which fixes
the client that ignores per-surface feedback and costs every other client the
modifiers only one card understands. See
[Graphics cards](configuration.md#graphics-cards). The copy is the mitigation,
not the fix: it is a blit per buffer plus a full-surface allocation on the
scanout card, cached for as long as the client keeps the source buffer
(`MAX_COPIED_BUFFERS` caps the cache). The shape of the copy — a wrapper around
the scanout renderer, the other cards' renderers moved out for the pass, the
GPU blit preferred and a CPU readback behind it — is written down in
`crates/viewport/src/cross_gpu.rs` and `crates/viewport/src/multigpu.rs`.

A buffer that *no* card can import is refused instead, which over
`linux-dmabuf` disconnects the client. That is the honest answer: the
alternative is a window that never appears anywhere, with nothing in the log.
Note the direction this used to fail in — the buffer was judged by the primary's
renderer alone, so a client that had been told by its per-surface feedback to
allocate for the second card was disconnected for doing exactly that. Every
online card is asked now, and one "yes" is enough.

`cross_gpu` is read once, when the cards are opened. A card that arrives
mid-session — an eGPU, or one coming back from a bus reset — does not re-narrow
the default advertisement: the `linux-dmabuf` global carries its default from
the moment it is created, and replacing it means every bound client watching
the protocol disappear. Per-surface feedback does follow the new card, so a
client that honours it is unaffected. Restart the session if `portable` needs
to account for a card that was not there at startup.

### Two screens with the same name

Connector names are handed out per card, so an integrated display controller and
a discrete card beside it both have a `DP-1`. The first card to claim a name
keeps it and the second gets the card index appended:

```
gpu 1: another card already has a screen called DP-1; this one is DP-1-gpu1
```

Nothing on a single-GPU machine is renamed. If a config file's `outputs` block
has stopped matching a screen on a two-card machine, this line is why, and the
name it prints is the one to use.

### Leases

`wp-drm-lease-v1` is per card: one global each, advertising that card's node, so
a headset on the discrete card is leasable. A lease request names a node, and
the card is looked up by it — the CRTC and plane handles in a lease only mean
anything on the device that issued them, and CRTC handles are small integers
handed out per device, so answering the wrong card's request would hand out a
handle that on that card is very likely a monitor.

### Everything else

Outputs are addressed by `OutputId { device, crtc }` rather than by CRTC alone.
A `crtc::Handle` is only unique within the device that issued it, and two GPUs
routinely hand out the same value — keyed on the handle by itself, a vblank from
the second card redraws an output on the first.

Each surface is told which GPU to allocate against, per frame, from the device
displaying it. The `linux-dmabuf` global carries one default feedback naming the
primary — right with one GPU, wrong with two, because a window on the second
card would be told to allocate for the first while the renderer that has to
import it belongs to the second.

That matters with one GPU as well. A client rendering on another device —
anything under `prime-run`, or the discrete half of a hybrid machine — takes the
main device from this feedback and allocates something that device can import.
Getting it right is the difference between a buffer that imports and one the
client is told to allocate again.

The feedback carries two tranches. The main one names the GPU's render node and
everything its renderer can import, which is what makes a buffer usable at all.
The preferred one carries `Scanout` and the formats this output's *primary
plane* accepts, which is what lets a fullscreen buffer go straight to the
display controller instead of through a composite.

That second tranche is why the feedback is per output rather than per GPU: plane
formats belong to a CRTC, and a monitor on the same card can have a different
set from the one beside it.

The scanout formats are intersected with what the renderer can import. A format
the plane takes and the compositor cannot read is no use — the moment anything
overlaps that surface it has to be composited, and a buffer that cannot be
sampled has nowhere to go. Advertising it would trade a rare zero-copy frame for
a window that vanishes when a notification appears over it.

Sharing a rendered frame between devices is implemented as a cross-GPU copy
(`crates/viewport/src/cross_gpu.rs`): where a client buffer cannot be imported
on the scanout card, it is copied through a helper card that can import it
(helper-card blit, with a CPU readback behind it), cached per buffer
(`MAX_COPIED_BUFFERS`) for as long as the client keeps the source buffer, and
the copy is shown. **Untested on real
multi-GPU hardware.** Every part of this was written on a machine with one GPU,
where every secondary path is unreachable: what can be checked without a second
card is checked by unit tests (`crates/viewport/src/multigpu.rs`), and the rest
is reasoning. Read it that way, and if you have two cards, the first thing to
look at is the startup log — it names every card, which is primary, and how many
outputs each brought up.

Which GPU is primary — the one clients and the shell allocate against — is the
part that bites on a hybrid laptop. The candidates are ranked by whether a Vulkan device actually
exposes them and then by what the seat calls primary — and where both GPUs pass
that test, which one gets used came down to the order the seat listed them.
That is a preference (battery or frames), not something the hardware answers.

```
VIEWPORT_GPU=card1 viewport
```

— or `--gpu card1`, or `"gpu": "card1"` in the config file, with the flag
winning over the variable and the variable over the file —

names one. Matched as a substring of the device path, so `card1`, `renderD129`
or a whole `/dev/dri/by-path/pci-0000:01:00.0-card` all work — the by-path names
are the only ones stable across reboots. A value matching nothing is reported
and then ignored, rather than silently falling back: that combination is
indistinguishable from the variable not existing, which is the state this was
added from.

The startup log names every GPU it found and which it took whenever there is
more than one, so the wrong choice is visible without guessing.


## A GPU that crashes and comes back

An overclocked card that pushes too far does not fail politely. The kernel
notices a job that never finished and resets the engine, which takes a second or
several; if that does not take, the driver falls back to a bus reset, which
unregisters the DRM device and registers it again. From userspace the second one
is indistinguishable from the card being unplugged and plugged back in.

Neither should cost the session, and `crates/viewport/src/recovery.rs` is what
makes sure it does not. The failure it exists for is quieter than a crash: a page
flip is queued, the reset eats it, the vblank that would say "that frame is on
screen" never arrives, and the output is skipped from then on as having a frame
already in flight. The compositor keeps running, keeps taking input and keeps
answering the control socket, with a frozen screen and nothing in the log.

So every queued flip is timed. One that has not come back within 1.2 seconds —
or a commit that failed outright, which is the same thing without the waiting —
starts a ladder, each rung tried once and given 1.5 seconds to work before the
next:

1. **Resume.** Clear the stuck flip, throw away the damage history, draw again.
   The whole fix when the reset only ate the event.
2. **Reactivate.** Take DRM master again and put the mode back, exactly as a VT
   switch back does — after a reset nothing the compositor believes about the
   device's state is known to be true.
3. **Rebuild.** Build a new renderer on the same card. A Vulkan device that has
   taken `VK_ERROR_DEVICE_LOST` fails every submission from then on and cannot
   be revived, while the GBM device under it is still good.
4. **Reopen.** Close the card and open it again. The only thing that helps when
   the DRM device was unregistered, and the one rung that repeats — with a
   backoff up to 30 seconds, because a card behind a bus reset comes back on its
   own schedule.

A vblank at any point puts the device straight back to healthy, so a card that
recovers at the first rung never reaches the second.

Whole-device hotplug is handled alongside it, because it is the same event.
A card that goes takes its outputs, its `wl_output` globals and its vblank source
with it — the last of those mattering most: a source watching a revoked fd polls
ready forever, which is a compositor burning a core over a GPU that is not there.
A card that arrives is matched back to the slot it left by its **PCI address**
rather than its node path, since a card that returns while anything still holds
an fd on the old one takes the next free minor and comes back as `card2`. A GPU
this session has never seen is added at the end of the list.

Device indices never shift. `OutputId { device, crtc }` indexes the device list
and every vblank closure has captured one, so a slot whose card is gone is kept
and the same card comes back into it.

In the log, the whole sequence names itself:

```
gpu 0 (DrmNode(card1)) stopped responding: resuming the flip chain
gpu 0 (DrmNode(card1)) stopped responding: resetting the device
gpu 0 (DrmNode(card1)) is answering again
```

Three lines and no third rung is a soft reset that took two tries. A run that
reaches `reopening the card` and then `is up; bringing its outputs back` is a bus
reset. One that reaches `will not open` and stays there is a GPU that is
genuinely gone — the retry keeps going for as long as the session does, so
re-binding the driver by hand brings the monitors back without a restart.

To cause one on amdgpu, **read** the debugfs entry. It triggers on the read and
has no write handler at all, so the obvious `echo 1 >` fails with a permission
error even as root, which reads like a lockdown or a mount problem and is
neither:

```
cat /sys/kernel/debug/dri/N/amdgpu_gpu_recover
```

`N` is the card's DRM minor; `cat /sys/kernel/debug/dri/N/name` says which card
it is. For the bottom rung — reopen, and the matching of a returning card by its
PCI address — take the device off the bus instead:

```
echo 1 > /sys/bus/pci/devices/0000:03:00.0/remove
sleep 5
echo 1 > /sys/bus/pci/rescan
```

Do either from SSH rather than from a terminal inside the session being reset.
Not only because a bug here leaves no way back in, but because that terminal is
one of the things that will not survive.

**The clients do not come back, and cannot be made to from here.** A reset loses
every context on the device, so anything drawing through Vulkan or GL — a
terminal with GPU rendering, a browser, a player — has the device torn out from
under it and dies. Surviving that is the client's own job, through robustness
extensions it has to ask for and handle; a compositor cannot do it on their
behalf. What this is answerable for is being there afterwards to open a new one
in, with the desktop, the shell and the layout intact.


## A video player dying with "Invalid stride"

Under heavy load — twelve 4K streams at once — a player using the zero-copy
video path occasionally dies outright:

```
error 6: Invalid stride (4096) or height (2160) for plane 0.
[vo/dmabuf-wayland/wayland] Error occurred on the display fd
```

That is a `zwp_linux_buffer_params_v1` out-of-bounds error, and a protocol error
kills the client: libwayland aborts. The compositor is right to send it, and the
cause is not on this side.

The check is `offset + stride * height` against the size of the file the plane's
descriptor refers to. Instrumenting it and reproducing on real hardware — 909
samples, three rejections — gives the answer directly:

```
pass:   link=/dmabuf:3945763-mpv   st_size=15728640
reject: link=/memfd:mpv (deleted)  st_size=94848  mode=0o100777
```

The rejected descriptor is not a DMA-BUF at all. It is a memfd belonging to the
player, a regular file of about 95 KB, where a 15 MB buffer should be. The
parameters around it are identical to the ones that pass — same offset, same
stride, same height, same modifier — which is why the wire log looks innocent:
it records the numbers, not what a descriptor points to.

So the client sends the wrong descriptor for plane 0, rarely and under load, and
the compositor refuses a buffer whose first plane is a small regular file. Both
halves are behaving correctly. Report it to the player.

Worth knowing for anything similar: nothing about this is visible from the
protocol trace, and the compositor's own log only says a buffer was refused.
`readlink /proc/self/fd/N` at the point of the check is what separates "the
measurement is wrong" from "the descriptor is wrong", and those two have
opposite culprits.


## Fallback

The load deadline is on the **first painted frame**, not on the load event. A
server that accepts the connection and then stalls, and a shell whose JS throws
before rendering, both leave the user at a black screen and both are invisible
to `load-failed`. On timeout the compositor loads `fallback.html`, which speaks
the same IPC — windows opened while offline are still tiled, listed and
closable.


## Running it in a virtual machine

It does work now, and `nix run .#vm` is the shortest way to see it: a NixOS
guest that boots straight into the compositor on a virtio-gpu, with the log
teed into the directory QEMU shares with the host. `scripts/arch-vm.sh` does
the same against an Arch cloud image with a built package installed into it.
What follows is what had to be true first, because most of it was not.

**Software Vulkan cannot drive it, and used to do so silently.** `vulkan-swrast`
(lavapipe) installs, `vulkaninfo` is happy, and the compositor would open it,
build a renderer and report success — because `for_node` falls back to any
Vulkan device when none of them owns the display's DRM node, which in a virtual
machine is always. The failure then surfaced somewhere else entirely, once per
output:

    Virtual-1: could not initialise: llvmpipe (LLVM 21.1.8, 256 bits) does not
    support DrmFourcc(AR24) with modifier 0xff

`0xff` there is `DRM_FORMAT_MOD_INVALID`, the implicit modifier a plane
advertises, and a software device cannot allocate for it. Every output failed
that way, the compositor came up with none, the shell was configured to `0x0`,
nothing was ever committed, and QEMU showed "Display output is not active" from
boot to shutdown. The renderer now asks for Vulkan on the display's own GPU
(`for_node_exactly`) and takes GLES when nothing owns it, which is the case
this paragraph describes.

A shell that traps a few seconds in — CEF took `SIGTRAP` at about thirteen
seconds, with no message — is worth suspecting of the same root cause before
anything else: a shell told its size is `0x0` has no good options.

**Accelerated Vulkan through virtio-gpu aborts.** With
`-device virtio-gpu-gl-pci,venus=on,blob=on,hostmem=2G` and `vulkan-virtio` in
the guest, the guest sees the host's GPU through Venus, the compositor gets as
far as setting a mode on `Virtual-1` — and then the *driver* calls `abort()`
five frames deep inside `libvulkan_virtio.so`, with nothing printed. That is
not this compositor failing a check; it is the driver ending the process.

Two smaller things the same guest showed, both fixed:

- A virtual machine usually has two DRM devices — the firmware's VGA and the
  virtio-gpu — and the seat calls the VGA primary. Scanning out on one device
  while drawing on another is a black screen at best, so the card is chosen by
  whether a Vulkan device claims it before falling back to what the seat says.
- Neither lavapipe nor Venus exposes a DRM node at all, so *no* card can match
  in a virtual machine. Refusing to start on that basis is wrong — the renderer
  imports buffers through `VK_EXT_external_memory_dma_buf` and does not need to
  own the display — so a mismatch is now a warning rather than an exit.

**It runs on OpenGL instead.** virgl gives a guest hardware GL through the GBM
platform, which is what the nested backend has always drawn with, so the DRM
path takes it when Vulkan cannot serve the display. A plain
`-device virtio-gpu-gl-pci` guest — no Venus, no `vulkan-virtio` — brings up a
desktop, and a terminal in it composites and reads back:

    qemu-system-x86_64 -enable-kvm -m 4096 -smp 4 -cpu host \
      -drive file=arch.qcow2,if=virtio \
      -device virtio-gpu-gl-pci -display egl-headless

`VIEWPORT_RENDERER=gles` or `--renderer gles` asks for it outright.
`VIEWPORT_RENDERER=vulkan` means Vulkan on whatever device there is, including
a software one that does not own the display — which is how to reproduce the
black screen above deliberately, and the only reason to want it.

## Render churn, and the frame-clock throttle

The compositor attempts far more renders a second than the screen can show, and
most find nothing to draw. Counted on a 240Hz machine with a video playing:
Firefox commits **17,232 times a second**, which becomes 23,432 output-dirty
marks and 7,843 render passes, against 240 vblanks, at around 60% of a core.

An earlier note here blamed the compositor's own `render_if_needed`, on the
strength of a counter that sat above that function's early return and so
counted calls that did nothing. Calls are cheap; the passes are not. The churn
is client commits, one render each.

Historically this rendered once per commit; rendering once a frame instead
measures far cheaper — 81% of a core down to 9% with a video playing — and is
the right shape. The outer loop
now only arms the frame clock; the clock does one `render_if_needed` for
everything that arrived since the last tick. Same 17,232 commits, ~240 renders,
and the compositor went from 87% of a core to 10% with the video still smooth.
This is what wlroots does, and why sway answers the same traffic without the
heat.

The obstacle was the GLib bridge, and it is gone. GLib owns the blocking wait
and watches calloop's epoll fd as a single source, so a calloop timer only fires
if GLib comes back round to let calloop dispatch it — and calloop keeps its
timers in a wheel it consults while *it* is the one waiting. A wheel entry is
not an fd, so it is invisible to the poll that is actually blocking. `prepare`
setting `*timeout = -1` was not the cause, only the thing that made it obvious.

The frame clock is now armed on a **timerfd**, watched as an ordinary calloop
`Generic` source. An expiring timerfd makes the epoll fd readable like any other
event, so GLib wakes for it. `crates/viewport/tests/frame_clock.rs` runs the
experiment both ways and is the record: a timerfd wakes an outer poll, a calloop
`Timer` does not.

Ways round it that were tried before that and did not work, so they are not
tried again:

- Hand GLib the clock's deadline as the poll timeout. The clock ticked — 199
  times a second with the browser stopped — and the desktop still froze, which
  never made sense at the time and still doesn't; the timerfd made the question
  moot.
- Return readiness from `prepare` when the frame is due. Broke input outright.
- Report the same from `check`. Also broke input.

Two smaller pieces go with it:

- `prepare` and `dispatch` no longer arm the clock on every pass. With a tick
  that actually fires, arming there re-arms the clock immediately after each of
  its own ticks, and it never stops. Commits arm it, which is where the work
  comes from.
- A tick remembers whether one was asked for while it was pending
  (`frame_pending`) and arms one more, so the surface whose invitation this tick
  was too early to send gets it on the next one rather than never.

## A terminal on an empty workspace shows nothing of what is typed

Fixed. The same root cause as above, in the other clock, and worth its own
section because it is the one a person actually notices.

Open one terminal on an otherwise empty workspace and type. Sometimes it works
and sometimes the text does not appear until a second window is on the screen,
or until the mouse moves. **The intermittency is the tell**, and it is what says
this is a wakeup problem rather than a rendering one.

rio paints through Mesa, and Mesa's Wayland WSI paces FIFO present mode with
`wp_fifo_v1` — `strings libvulkan_radeon.so` has `wp_fifo_v1` and
`wp_commit_timing` in it. So every frame rio draws commits with a barrier, and
the *next* commit is held until the compositor releases it. There are exactly
two things that release one: `on_vblank`, and `arm_barrier_tick`. A held commit
makes no damage, so there is no frame, so there is no vblank, so `on_vblank`
never runs — the tick is the only way out, and the tick was a `calloop::Timer`.

Which is invisible to GLib's poll, as above. It fired only when GLib woke for
some other reason: the shell is a WebKit page with a clock in it, so GLib does
wake, at whatever moment WebKit's own timers happen to fall. That is the
intermittency exactly — a barrier due in four milliseconds released after
however long it takes something unrelated to happen. Two windows, or a moving
mouse, mean the loop is being woken constantly and the tick is never late.

Both clocks are on timerfds now, one each. Not one shared fd: they are armed
from different places and fall due independently, so arming either on a shared
timer would move the other's deadline, and the loser would be the one nothing
else can rescue. `two_clocks_do_not_swallow_each_other` in
`tests/frame_clock.rs` is the guard.

Still on calloop timers, and so still late by however long GLib sleeps: the
one-second idle and lock check, the two-second status tick, the layout watchdog
and the pick timeout. All of them are slow enough that lateness is cosmetic
rather than a freeze, but a bar clock that stutters on an idle desktop is this,
not the shell.

Whatever touches this has to be verified with **every other client closed**, not
just with a video playing.

Four earlier attempts cost more than they saved, all by trying to do less work
per commit rather than fewer renders. `VIEWPORT_COALESCE`, the env var that
switched the first of them on for A/B testing, is gone with them. Recorded so they are not tried again in
the same form:

- Holding attempts to one a frame, anchored to the last attempt. Merges any two
  commits sharing a window, which halves a client already at panel rate.
- Skipping commits that attached no buffer and asked for no damage, read after
  `on_commit_buffer_handler` has already taken both. Every paint looks empty
  and the client freezes on one frame.
- The same read before that call, and again over the whole surface tree to
  catch sync subsurfaces. Still misses paints; video goes stale.
- Suppressing a second pass on an output that just found nothing, until the
  frame clock clears it. Correct only if something always comes back for the
  output — and with no client committing, nothing armed the clock, so the
  screen stayed dirty and never drew.

What is genuinely fixed is that frame callbacks no longer depend on a render
happening. They have their own clock (`arm_frame_clock`), which ticks at the
refresh rate while clients are committing and stops when they stop. Without it
any damage-driven rendering deadlocks: no damage, no render, no callback, and a
client that paints only when invited never paints again.

The lesson for anything that changes pacing: CPU and delivered frames move in
opposite directions, and only one of them is visible to a person. Count frames
actually submitted per output rather than renders avoided, and have someone
watch a video. A "renders finding nothing: 7,316/s → 73/s" line looks like a
total win while real frames are going in the bin with the wasted ones.

What a guest gives up: colour management and HDR, which are the Vulkan
renderer's; DMA-BUF screen sharing, which takes the shared-memory path instead;
and the copy of the shell's frame, without which WebKit's next paint can land
in the buffer being sampled and the shell can flicker. All three are warned
about once and none of them stop a session.
