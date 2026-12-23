# IPC and writing a shell

## On this page

- [IPC](#ipc)
- [Writing a shell](#writing-a-shell)
- [Remembering the layout](#remembering-the-layout)
- [Workspaces](#workspaces)

## IPC

Two transports, one dispatch table.

The page uses the script message handler, which works regardless of the shell's
origin and is unaffected by CORS or mixed-content rules:

```js
window.webkit.messageHandlers.viewport.postMessage(JSON.stringify(msg));
window.addEventListener('viewport', e => handle(e.detail));
```

The bridge is privileged: a message from it can run a command, open a window,
or drive the session. It is installed only in the page's top frame, and the
page must be a `file:` or loopback `http(s)` URL unless the session was started
with `VIEWPORT_ALLOW_REMOTE_SHELL=1`. A remote origin that needs that override
should be one the session trusts with the same authority as the compositor.

External tooling uses a UNIX socket of newline-delimited JSON:

```sh
socat - UNIX:$VIEWPORT_SOCKET
```

`viewport msg` is that socket with the message named rather than spelled, and is
installed with the compositor because it *is* the compositor — the same binary,
so the client and the protocol it speaks are never two versions:

```sh
viewport msg -t view.focus --id 12
viewport msg -t output.query --pretty
viewport msg -t output.configure --name DP-1 --mode.width 2560 --mode.height 1440
viewport msg -t shell.command --command output.focus --args right
viewport msg -t subscribe view.focused view.removed   # follow events until ^C
viewport msg -t quit
viewport msg --help                                   # every message and its fields
```

The type is the wire name and the fields are the wire fields, so anything in the
tables below can be sent without learning a second vocabulary. Values are read
as JSON where they parse as one and as text where they do not — `--id 12` is a
number, `--name DP-1` is a string, `--enabled false` is a boolean, and a flag
with nothing after it is `true`. A nested field is dotted (`--mode.width`), and
`--raw '{"type":"..."}'` sends an object verbatim.

It finds the session from `$VIEWPORT_SOCKET`, then from
`$XDG_RUNTIME_DIR/viewport-$WAYLAND_DISPLAY.sock`, then from the newest socket
in that directory — which is the session just started, and so the one being
escaped from on a second TTY. `--socket` names one outright.

A query prints its answer and stops; anything else exits once the compositor has
handled it, and a refusal is a non-zero exit with the reason on stderr. Handled
rather than after a wait: an accepted message is answered with nothing, so the
client sends a `viewport.msg.barrier` behind it — a type no build dispatches, so
it is refused before dispatch, on that connection alone — and reads until that
refusal comes back. The connection is dispatched in order, so anything the
compositor had to say about the first message is already in front of it. If the
refusal never comes the outcome is unknown rather than successful, and the exit
says so: a message the compositor may never have looked at is not one the client
can claim was taken. `--timeout` (default 2 seconds, `0` waits) is how long that
confirmation is given. Usage mistakes exit 2 without sending anything: a field the message does
not have is refused rather than dropped, because serde ignores what it does not
recognise and `--visable false` would otherwise report success for the opposite
of what was asked.

### Compositor → shell

| Message | Payload |
| --- | --- |
| `config` | `layout` (a built-in or declared extension), optional `layout_extensions[]` of `{name,url}` with local paths already resolved, optional `widget_extensions[]` of `{name,url}` with local paths already resolved (the scripts a `custom` bar widget loads by name, so a widget named in `bar_widgets` or `bar_items` as `type: custom` has something to run), `logo`, `tutorial`, `binds[]` of `chord`, `action`, optional `mode` and optional `description` (what the config file's `bindd` said the binding is for, shown in place of the action wherever bindings are listed) — the keymap as the compositor will really act on it, in the order it matches; optional `bar`, `bar_blur` (whether the floating `auto` bar blurs the windows behind it; always present, and absent from the config file means on), optional `rules[]`, optional `theme{}`, optional `wallpaper` (the desktop background: a URL, already resolved and encoded, a CSS value such as `#1a1b26` or a gradient, or a video URL the shipped shell plays as an animated wallpaper) and `wallpaper_mode` (`fill`, `fit`, `stretch`, `center` or `tile`; absent is `fill`; a video in `tile` fills the screen, since a film cannot repeat), optional `clock{locale,hour12,format}` (how the bar writes the clock and the calendar under it — a BCP 47 tag, a twelve/twenty-four-hour choice, and a strftime-style template; absent means the shell uses the locale its engine runs under, which is the one thing the compositor cannot name for it), `osk` (`"auto"`, `"manual"` or `"off"` — whether the on-screen keyboard may raise itself, and whether `Mod4+Shift+k` still works if not; always present, unlike most of this message, since the compositor always has some answer for it), and `dark_mode` (whether applications are being told to draw themselves dark; always present, for the same reason `osk` is, and painted by nothing in the shell — it is the settings panel's switch reading its own position), optional `wallpaper_extensions[]`, `notification_extensions[]`, optional `notification_extension`, `gaps`, `border`, `cursor`, `opacity`, `motion`, `group`, `bar_widgets`, `bar_items`, `focus_crosses_outputs`, `tiling_mode`, `workspaces`, `background_terminal`, optional `wallpaper_extension`, `wallpaper_options`, `output_wallpapers`, `wallpaper_oled_guard`, `game_mode`, `lock_transparent`, `decorations`, `layer_rules`, `tray`, `clipboard_history`, `icon_theme`, `idle`, `lid`, `keyboard`, `input`, `notifications`, `magnify`, optional `extensions{enabled,hot_reload,enable,disable}` — the full `Config` payload is defined in `crates/viewport-ipc/src/event/config.rs` |
| `config.saved` | `path` — the runtime settings were written down, in answer to `config.save`. The path is in it because the overlay file is a thing to go and look at, or to delete when the config file should be in charge again |
| `modifiers` | `logo` (whether Mod4 is held; only sent while `bar` is `"auto"`) |
| `view.added` | `id`, `title`, `app_id`, optional stable xdg-toplevel `tag`, `output` (name of the output it opened on), `replay`, `xwayland` (true for an X11 client under Xwayland, which a rule can match on and the shell cannot work out for itself), `content` (`"game"`, `"video"`, `"photo"` or `"none"`, what the client says it is showing through `wp_content_type_v1`; a later change arrives on `view.props`), `floating`, compositor-owned `minimized`, `width`, `height`, `min_width`, `min_height`, `parent` when this window is a dialog of another, optional nearest-first `ancestors` containing only view IDs whose native Wayland process ancestry was verified by the compositor, optional `rect` (`x`, `y`, `width`, `height` in layout pixels: the last `view.layout` resolved rectangle) and optional `pid` (the kernel-reported Wayland client process). `rect` and `pid` are carried only in a trusted client's `view.query` reply; a live announcement, an untrusted query and a window the shell has not laid out yet omit both, so an untrusted read is byte-identical to the older message. For an X11 window `pid` is absent — Xwayland's pid is not the application's, and `_NET_WM_PID` is client-supplied |
| `view.props` | `id`, `title`, `app_id`, optional stable xdg-toplevel `tag`, optional `icon` (a name to look up in the icon theme, from `xdg-toplevel-icon`; omitted when the client has not said one, so a shell written against the older message sees what it saw before), and `content` (`"game"`, `"video"`, `"photo"` or `"none"`, from `wp_content_type_v1` — what the window is showing, changing while it is open, and what the content rules match on) |
| `view.configured` | `id`, `width`, `height` — the size the client was actually configured with, sent only when that is not the size the shell asked for and only when the answer changes. A client configured below its minimum may ignore it, so the compositor raises the configure to that minimum; a shell that is not told goes on holding a rectangle for a window of a different size |
| `view.parent` | `id`, and `parent` when it has one — whose dialog this is, said after the window was announced. `view.added` carries it when it is known by then; a portal window (a file chooser, in another process) is parented over xdg-foreign long after it maps, and this is the only way the shell hears about it |
| `view.removed` | `id` |
| `view.anr` | `id`, `app_id`, `title` — the window has stopped answering the compositor's ping (`misc.enable_anr_dialog`); the shell shows a wait-or-force-quit dialog and answers with `view.anr_resolve` |
| `view.anr_resolved` | `id` — the dialog for a window flagged `view.anr` comes down: it answered its ping again, or nobody answered the dialog within its grace and the compositor resolved it as `wait`, so the shell takes it down |
| `view.focused` | `id` (`0` means the shell itself holds focus) |
| `viewport.snapshot.complete` | `seq` (process-monotonic snapshot identifier), `focused` (the focused view id at snapshot time; `0` means no window holds focus, the shell does), `full` (true when this was a complete snapshot: `view.added` carried every mapped window; false when it was a delta against the requested `since`). Terminates every `view.query` reply, including when zero windows are mapped; a shell ignores the unknown type |
| `output.layout` | `outputs[]` with `name`, `make`, `model`, `serial`, optional EDID `physical_width_mm` and `physical_height_mm`, `enabled`, `active` (the one the shell last named through `output.active`), `x`, `y`, `width`, `height`, `usable_x`, `usable_y`, `usable_width`, `usable_height`, `hdr`, `hdr_capable`, `scale`, `transform`, `modes[]` |
| `workspace.request` | `action` (`activate`, `deactivate`, `assign`, `remove`, `create`), optional `id`, `name`, `output` — a client outside the shell asked for something through `ext-workspace-v1`. See [Workspaces](#workspaces) |
| `shell.command` | `command`, `args[]` — a keybinding forwarded for the shell to act on |
| `gesture.begin` | `kind` (`swipe` or `pinch`), `fingers` — start of a live sequence the shell claimed with `gesture.capture` |
| `gesture.update` | `kind`, cumulative `dx`, `dy`, and, for a pinch, cumulative `scale` and `rotation` since begin |
| `gesture.end` | `kind`, `cancelled` — completion or cancellation of the captured sequence |
| `session.restore` | `state` (whatever was last saved, or empty) |
| `session.lock.state` | `locked` (whether the session is locked right now) — the compositor's authoritative answer to `session.lock.query`, sent to the asker alone |
| `session.lock` | `generation`, `can_authenticate` — the session is locked and the shell draws the lock screen. Sent only where `idle.lock_command` is unset, since a configured locker draws its own. While it is up the compositor draws the shell's buffer and nothing else — no windows, no layer surfaces, no wallpaper — so the page must cover itself completely and opaquely; what it leaves uncovered is its own desktop showing through. `generation` identifies this lock and comes back on `session.lock.drawn` and `session.unlock`; a message naming any other one is dropped. `can_authenticate` false is a machine whose libpam would not load, which is a lock screen that will refuse every password — still a lock screen, and worth saying out loud rather than swallowing every attempt |
| `session.lock.error` | `generation`, `message` — the password was refused, in PAM's own words. "Wrong password" and "your account has expired" are different problems and only one of them is worth trying again |
| `session.unlock` | — the session is not locked any more; take the lock screen down. Sent on a correct password and also on an unlock the shell had no part in, such as an external locker taking the session over |
| `status.update` | `cpu`, `memory`, `load`, `net_rx`, `net_tx`, `disk_free`, `disk_total`, `mounts[]` with `path`, `free` and `total` for the bar's per-mount disk widgets (empty, and omitted, when none asked), `volume`, `muted`, `mic_volume`, `mic_muted`, `brightness`, and optional `osd` (`volume`, `microphone`, or `brightness`) naming a hardware-key change that should receive transient feedback. Unavailable numeric levels are `-1` |
| `notification.add` | `id`, `app_name`, `icon`, `summary`, `body`, `urgency`, `timeout`, `at` (seconds since the epoch, `0` where it was not stamped), `actions[]` with `key` and `label` |
| `notification.close` | `id` — the application withdrew it |
| `notification.history` | `entries[]`, each shaped exactly like a `notification.add` — what has been notified and is still kept, newest first, whenever it changes and in answer to `notification.list` (on the asking connection alone). The record the compositor keeps once the popup has gone; a notification acted on or withdrawn by its sender leaves it, one that merely expired or was dismissed stays. Empty when `notifications.history` is `0` |
| `tray.update` | `items[]` with `id`, `title`, `status` (`active`, `passive`, `needs-attention`), `icon` (a `data:` URL, or absent), `tooltip`, `is_menu`, `has_menu` — the system tray, whole, whenever any part of it changes |
| `clipboard.history` | `entries[]` with `id` and `text` — the clipboard history, newest first, whenever it changes and in answer to `clipboard.query` (on the asking connection alone); `text` is a bounded preview (the first 4096 bytes of the entry), since what is pasted is served from the compositor's own copy by `clipboard.paste` |
| `launcher.list` | `generation` (the number of queries the compositor has answered) and `apps[]` with `id`, `name`, optional `icon` (a `data:` URL, already resolved from the installed themes) and optional `detail` (the entry's keywords, or its main category) — the applications the launcher can start, in answer to `launcher.query`. The scan is the compositor's: the shell is a web page and cannot read `XDG_DATA_DIRS`. The command line itself never crosses the wire; `launcher.launch` names an `id` and carries the list's `generation` back, and the compositor starts what it scanned |
| `mpris.update` | `player` with `id`, `title`, `artist`, `album`, `status` (`playing`, `paused`, `stopped`), `art`, `can_go_next`, `can_go_previous`, `can_pause`, `can_play` — what is playing, when it changes. Absent `player` means nothing is. Sent only while a media widget is on the bar |
| `power.update` | `batteries[]` with `percentage`, `state` (`charging`, `discharging`, `full`, `empty`, `unknown`), optional `time_to_empty` / `time_to_full`; `on_battery`; `lid_closed`; optional `profile`; `profiles[]` — charge, lid and power profiles, when they change. Empty `batteries` means nothing to show. Sent whenever the power worker is running (a battery widget, or a lid policy) — the shell's low-battery warnings ride it with no widget drawn |
| `osk.wanted` | `wanted` — the client with keyboard focus just enabled or disabled a `zwp_text_input_v3`, i.e. asked for (or stopped asking for) an on-screen keyboard. Sent only on the edge, and only as accurately as `sync_osk_wanted` in `input.rs` can notice one without a dedicated callback — see its doc comment. Never sent true at all unless `config.osk` is `"auto"` and the seat has seen a touch device; see `config`'s own row above. The reference shell raises and lowers its own keyboard on this; a shell with a real keyboard attached is free to ignore it |
| `network.update` | `available` (whether NetworkManager answered at all), `wireless`, `enabled` (the radio), `scanning`, `state` (`connected`, `connecting`, `disconnected`, `unknown`), `wired`, optional `ssid`, `access_points[]` with `ssid`, `strength` (0–100), `security` (`""`, `wep`, `wpa`, `wpa2`, `wpa3`, `owe`, `enterprise`), `known`, `active`, and optional `error` — the wireless radio and what it can see, whenever it changes. One row per network name, strongest first, the one in use above them. Sent only while a picker is open, and once after each `network.connect`, `network.disconnect` and `network.radio` asked for from outside one, so a verb sent with `viewport msg` reports its effect and any `error` it met |
| `bluetooth.update` | `available`, `powered`, `discovering`, `adapter` (its name), `devices[]` with `address`, `name`, `icon` (a freedesktop icon name), `paired`, `trusted`, `connected`, optional `rssi` (dBm, only while the adapter can hear it), and optional `error` — the adapter and its devices, whenever they change. Connected first, then paired, then whatever the scan found. Sent only while a picker is open, and once after each `bluetooth.power` and `bluetooth.device` asked for from outside one, so a verb sent with `viewport msg` reports its effect and any `error` it met |
| `tray.menu` | `id`, `x`, `y`, `items[]` with `id`, `label`, `kind` (`standard` or `separator`), `enabled`, `toggle` (`checkmark` or `radio`), `checked`, `icon`, `children[]` — an item's menu, fetched and ready to draw. Only for items that publish one; the rest draw their own window |
| `tray.menu.closed` | `id` — the menu was taken down by Enter or Escape sent over the control socket, so the page should draw it no longer. The application has already been told, so nothing is to be sent back |
| `screencast.pick` | `id`, `sources[]` with `kind` (`"output"`, `"window"`, `"all-outputs"`, `"follow-window"` or `"follow-output"`), `label`, `detail`, and `selected` — an application has asked to share the screen, and this is the list to draw with the highlight where the compositor is holding it. Re-sent whole every time the highlight moves. `devices[]` — some of `"keyboard"`, `"mouse"`, `"touchscreen"`, in that order — is present only when the request is the RemoteDesktop portal rather than ScreenCast: the application is asking to *drive* this machine, and the chooser has to ask that question in its own words. A remote request may carry no `sources[]` at all, which is a session that types without watching and a dialog that is a plain yes or no. Optional `purpose` (`"input-capture"` when local input events leave the compositor through a RemoteDesktop session; empty and omitted for an ordinary share) says why the request is being made, which is the sentence the chooser has to put in front of somebody |
| `screencast.pick.done` | `id` — the choice was made or abandoned; take the chooser down |
| `screencast.active` | `active` — whether at least one screencast stream is active. Replayed when the shell reconnects so privacy-sensitive shell policy does not depend on seeing the original start event |
| `shortcuts.pick` | `id`, `app` (what the application calls itself, empty where the portal frontend could not say), `shortcuts[]` with `id`, `description` and `trigger` — an application is asking to be told when these chords are pressed while something else has focus. Its own message rather than a third shape of `screencast.pick` because it is a third question, and there is nothing to highlight: the answer is yes or no to the whole list, so it is sent once rather than re-sent per keypress. `trigger` is spelled the way `binds` spells a chord, because the person answering is comparing it against the keyboard in front of them. See [Global shortcuts](protocols.md#global-shortcuts) |
| `shortcuts.pick.done` | `id` — answered or abandoned; take the dialogue down |
| `ai.usage` | `usage[]` with `provider`, optional `primary`, `secondary`, `remaining`, `primary_seconds`, `secondary_seconds`, `primary_reset`, `secondary_reset` — the normalised result of polling each configured AI provider's usage API; failed providers are omitted. Private (see `Event::is_private`); only the shell and the compositor binary receive it |
| `ai.auth` | `provider`, `state` (`pending`, `complete` or `error`), optional `url`, `code`, `message` — progress of an interactive provider OAuth login (`ai.login`); `pending` carries the one-time device code (`url` and `code`), `complete`/`error` finish it. Private for the same reason as `ai.usage` |
| `shell.reload` | — throw the page away and load it again, ignoring the HTTP cache. Sent to out-of-process shell processes on reload (the in-process engine is reloaded directly); a shell that forwards events ignores unknown types. See `reload_shells` in `shell_watch.rs` |
| `extensions.list` | `extensions[]` of `{id,name,slot,script,style?,revision,version?,description?,options?}` — the active user shell extensions discovered on disk, with asset paths validated and resolved to cache-busted `file://` URLs. Replayed on `view.query` and sent in answer to `extensions.query`. See [User shell extensions](shell-extensions.md) |
| `extensions.changed` | `extensions[]` (full authoritative list), optional `changed[]` (IDs added or modified) and optional `removed[]` (IDs removed or disabled) — broadcast when watched extension directories change on disk, on `extensions.reload`, or when `config.extensions` changes the active set |
| `error` | `context`, `message` |

The chooser is drawn by the shell and steered by the compositor, which is the
same split the overview runs on. The shell receives no input of its own, so the
keys are routed here: the compositor takes the keyboard while a chooser is up
and re-sends the list with a new `selected` on each press.

Two of the five kinds name a particular thing. The other three do not, and are
re-resolved on every frame of the share:

| `kind` | What is captured |
| --- | --- |
| `output` | that monitor, for as long as it exists |
| `window` | that window, on whichever screen it is on, without whatever is covering it |
| `all-outputs` | every monitor at once, in one picture, laid out as they are on the desk |
| `follow-window` | whichever window has the keyboard, changing as focus does |
| `follow-output` | whichever monitor is being worked on, changing as that does |

The last three are offered only where they mean something: `follow-window`
needs a window to follow, and `all-outputs` and `follow-output` need a second
monitor — on a laptop both would be the row above them. A following source
whose target has gone away for a moment — focus on the desktop, a monitor
unplugged — feeds no new frames rather than tearing the share down, so the
consumer sees the last picture until there is something to point at again. It
also renegotiates its size whenever what it is following is a different shape,
which consumers handle but not always gracefully.

### Shell → compositor

Also accepted on the UNIX socket, which speaks the same message set.

| Message | Payload |
| --- | --- |
| `view.layout` | `id`, `x`, `y`, `width`, `height`, optional `clip{x,y,width,height}`, optional `scale`, optional `frame{x,y,width,height}`, optional `floating`, optional `square` (the shell drew this window square — smart radius on a lone window — so the compositor crops no corner off its client) |
| `view.visible` | `id`, `visible` |
| `view.fullscreen` | `id`, `fullscreen` — tells the client, which rearranges itself on the state |
| `view.maximized` | `id`, `maximized` — tells the client while the shell preserves its prior layout place |
| `view.minimized` | `id`, `minimized` — sets compositor-owned minimize state; minimized windows keep their taskbar and layout-tree place |
| `view.focus` | `id` |
| `view.close` | `id` |
| `view.opacity` | `id`, `opacity` (0–1) |
| `view.opacity_rule` | `id`, non-negative `opacity` multiplier — stable window-rule policy, separate from animation opacity |
| `view.capture` | `id`, `capture` (required boolean) — changes whether capture paths may include this window; windows allow capture by default. The answer is explicit and stands until the next `view.capture`: a later title, app-id or tag change does not re-derive a conservative denial over it, and neither does a config reload. Losing the shell (its process dying, or the embedded web process) forgets these answers and falls back to the conservative rule until a shell speaks again |
| `view.tearing` | `id`, `tearing` (required boolean) — the current first-matching rule asks for tearing on this window (Hyprland's `tearing` effect). Required so a malformed rule cannot silently grant it |
| `view.blur` | `id`, `blur` (required boolean) — the current first-matching rule asks for blur behind this window (Hyprland's `blur` effect): the same framebuffer effect a client gets from `ext-background-effect-v1`, forced onto a window that never asked for it. Required for the same reason, and drawn only where the renderer can run the effect — `docs/configuration.md` covers the rule and where blur draws |
| `view.idle_inhibit` | `id`, `inhibit` (required boolean) — the current first-matching rule keeps the session awake (Hyprland's `idle_inhibit` effect). Required for the same reason |
| `view.confine_pointer` | `id`, `confine` (required boolean) — the current first-matching rule confines the pointer to this window while it is focused (Hyprland's `confine_pointer` effect): motion is clamped to the window's box without the client asking for a constraint, and a client's own pointer lock still wins. Required for the same reason |
| `view.anr_resolve` | `id`, `action` (`"wait"` or `"quit"`) — the shell's answer to a not-responding dialog (`view.anr`): `quit` forces the window's client closed with the protocol's unresponsive error, `wait` leaves it be. Either clears the flag |
| `view.decorations` | `id`, optional `decorate` (boolean or null) — the current first-matching rule asks for server decorations on this window, or, with null or absent, hands the decision back to the global policy (Hyprland's `decorate` effect) |
| `view.query` | optional `since` (a snapshot `seq` from a previous reply) — answers the client that asked; without `since`, or with one that is unknown, expired or from another trust scope, with `config`, a `view.added` for every mapped window (trusted askers also get `rect` and `pid` on each), a `viewport.snapshot.complete` terminator (`full: true`) carrying `seq` and `focused`, and a `view.anr` for every window still flagged as not responding (so a reloaded or restarted shell gets a dialog it did not live through). With a `since` this scope still holds, answers with only the windows added/changed as `view.added`, the windows gone as `view.removed`, and the terminator (`full: false`) with the new `seq` — the config is not resent |
| `shell.focus` | — |
| `background.focus` | — (toggles the keyboard onto the wallpaper terminal and back) |
| `shell.overview` | `active` |
| `shell.overlay` | `rects[]` of `x`, `y`, `width`, `height`, optional `passthrough`, `keep_focus`, optional `blur` — everywhere the shell has drawn something that belongs above the windows. Sent whole; an empty list means nothing does. `blur: true` asks the compositor to blur the windows behind that rectangle the way a client's `ext-background-effect-v1` request would, for the pieces of the page that are meant to be glass; drawn only where the renderer can run the effect. See [Drawing in front of the windows](#drawing-in-front-of-the-windows) |
| `screencast.rect` | `x`, `y`, `width`, `height` — the older single-rectangle form of `shell.overlay`, still accepted; a zero size means nothing is above the windows |
| `session.save` | `state` (opaque string, but a complete JSON object carrying a top-level `version` of `1` — an empty, truncated, or header-less blob is refused, answered with an `error` naming the reason, and the previous layout kept. Everything below `version`, `workspaces` included, is the shell's and is not inspected here) |
| `session.query` | — |
| `session.lock.query` | — asks whether the session is locked right now. Answers the asker alone with a `session.lock.state`; unlike the `session.lock`/`session.unlock` broadcasts, it is authoritative for a connection made after a lock has already started |
| `session.lock` | — lock the session now, which is the one thing the `lock` binding, the idle deadline and the lid all do. What locking *means* is the compositor's answer, not this message's: `idle.lock_command` if the config names one, the shell's own lock screen if it does not. Not a `power.action` verb, because those three go to logind and this one does not |
| `session.lock.drawn` | `generation` — the shell has painted the lock screen for that lock. The compositor draws no part of the shell's buffer on a locked screen until this has arrived *and* a further frame has landed after it; send it from a double `requestAnimationFrame` so the frame it refers to has really been submitted. Sent early it costs nothing (the frame requirement still holds); not sent at all is a black screen for as long as that lasts, which is the safe direction and the point |
| `session.unlock` | `generation`, `password` — somebody typed a password. The compositor hands it to PAM on a thread of its own and answers with `session.unlock` or `session.lock.error`; there is no third answer and nothing here is told whether a password was close. An attempt naming a lock that has ended is dropped rather than checked, and one sent while another is still with PAM is dropped too |
| `notification.action` | `id`, `action` (the key the application supplied, not the label) |
| `notification.dismiss` | `id` |
| `notification.expire` | `id` |
| `notification.list` | — the history, please; what the centre asks when it opens |
| `notification.forget` | optional `id` — forget one, or all of them. Forgetting is not closing: no sender is told, because it was already told when the popup went |
| `tray.activate` | `id` (from `tray.update`), `button` (`primary`, `secondary` or `menu`), `x`, `y` — where the icon is, which is where the application will put its own menu |
| `tray.scroll` | `id`, `delta` (wheel steps, positive is up, clamped to ±255), `orientation` (`vertical` or `horizontal`) |
| `clipboard.query` | — the history, please; what the picker asks when it opens |
| `clipboard.paste` | `id` — put that entry back on the clipboard, with the compositor as its owner |
| `clipboard.forget` | optional `id` — forget one entry, or all of them |
| `launcher.query` | optional `filter` (absent is the unfiltered list) — the applications the launcher can start, please; what the picker asks when it opens and on every keystroke of its filter. The answer is a `launcher.list` |
| `launcher.launch` | `id` (from the last `launcher.list`) and `generation` (that list's) — start that application. The process is handed an xdg-activation token minted for it, so the window that appears opens focused rather than behind whatever the user moved on to. The picker sends a query on every keystroke and does not wait for the answer before it lets the user press Enter, so a launch that names a generation the compositor has moved past is a row from a list that is no longer the one on screen, and it is refused |
| `mpris.control` | `action` (`play-pause`, `next`, `previous` or `stop`) — a button on the media widget, sent to whichever player the compositor last reported |
| `ai.login` | `provider` — start an interactive OAuth login for an AI bar provider. Currently `openai` only; an unknown provider is refused with an `error` (`no OAuth login for "<provider>"`), answered as `ai.auth` events (`pending` with `url`/`code` for the device flow, then `complete` or `error`) |
| `power.profile` | `profile` (`power-saver`, `balanced`, `performance`, or a name the last `power.update` listed) — switch the power-profiles daemon |
| `power.action` | `action` (`suspend`, `reboot` or `poweroff`) — the row on the battery picker named that. All three go to logind's `Suspend`, `Reboot` and `PowerOff`, the same `Suspend` call the lid policy makes on a hinge close. They are answered whether or not a battery widget is on the bar: a desk with a lid set to off and no daemon is still a machine. Quitting is not one of them — it is `quit`, because this compositor is the session, and two ways to leave would mean two different things |
| `osk.key` | `keysym` (an X11/XKB keysym), `pressed` — one key of the on-screen keyboard, going down or coming back up. Handed straight to `inject_keysym`, the same call remote-desktop keyboard injection uses; see its doc comment in `input.rs` for why this is key injection rather than `zwp_input_method_v2`'s `commit_string`, which this compositor also has wired up and does not use here. A tap is `true` immediately followed by `false`; a key held down is `true` once and `false` on release, and the seat's own keyboard repeat — already running for every other key on this desktop — does the rest |
| `network.scan` | optional `enabled` (absent means yes) — a picker is open: read the list, scan, and keep sending `network.update`. `false` when it closes, which stops both |
| `network.connect` | `ssid`, optional `passphrase` — join a network. With no passphrase this activates the saved connection, which is what `known` on an access point means; a secured network with no saved connection is refused with an `error` rather than persisted as an open profile. With one, NetworkManager creates a connection and keeps the secret in its own store. A passphrase supplied for a network that already has a saved connection replaces the saved secret there (under the scheme that profile already uses), so a corrected secret can be retried without deleting the profile by hand; an enterprise profile, having no passphrase slot, refuses it instead. An SSID longer than 32 bytes, or a passphrase outside its scheme's length (8–63 characters for WPA/WPA2/WPA3, a WEP key shape for WEP), is refused before NetworkManager is asked. A plain passphrase join for an enterprise network is refused: 802.1X needs a profile set up with nmcli, not a pre-shared key. A no-passphrase join for a name the scan never classified is refused rather than stored as an open profile under whatever the name is; open the picker (which classifies it) or supply the passphrase |
| `network.disconnect` | — leave the wireless network in use. The saved connection is left alone |
| `network.radio` | optional `enabled` (absent toggles) — the wireless radio |
| `bluetooth.scan` | optional `enabled` (absent means yes) — a picker is open: read the device list, start a discovery, and keep sending `bluetooth.update`. `false` when it closes, which stops both |
| `bluetooth.power` | optional `enabled` (absent toggles) — the adapter |
| `bluetooth.device` | `address` (from `bluetooth.update`), `action` (`pair`, `connect`, `disconnect`, `trust`, `untrust` or `forget`) — `connect` is the compound one a picker sends for a row that was tapped: it pairs first when the device is not paired, trusts it, then connects |
| `tray.menu.click` | `id`, `item` — a row of an open menu was chosen, named by the id the application gave it. The application is told `clicked` for that row, then `closed` for every submenu the menu left open and for the root — the same events `enter` sends |
| `tray.menu.closed` | `id` — the menu was dismissed without a choice |
| `tray.menu.key` | `id`, `key` (`up`, `down`, `left`, `right`, `enter`, `escape` or `hover`), optional `item` — what the shell did to an open menu, and the row it happened to. The shell steers its own menu and names that row; the compositor passes the change on to the application as the `com.canonical.dbusmenu` events the specification expects — `hovered` for a move or for the pointer landing on a row, `opened` and `closed` for a submenu, `clicked` for a chosen row — and remembers the highlight and the open submenus so a menu that goes away closes every level it left open. `enter` and `escape` end the menu and answer with `tray.menu.closed` |
| `output.configure` | `name`, `enabled`, `mode{width,height,refresh}`, `x`, `y`, `scale`, `transform`, `mirror`, `vrr` (`off`, `always`, `fullscreen`, `game-or-video`), legacy `adaptive_sync` |
| `workspace.list` | `workspaces[]` with `id`, `name`, optional `output`, `active`, `urgent`, `hidden` — the whole list, whenever it changes. See [Workspaces](#workspaces) |
| `output.confirm` | — the screen came back and somebody can read it: cancel the pending revert. See below |
| `output.revert` | — and the other answer: put the monitors back now rather than waiting out the deadline. Nothing pending is not a refusal, because the deadline may have fired a moment earlier |
| `output.hdr` | optional `name` (default: active output), optional `enabled` (absent toggles) |
| `output.active` | `name` — which output the shell considers active |
| `gesture.capture` | `gestures[]` of `kind` (`swipe` or `pinch`) and `fingers` — replace the live gesture kinds the shell owns. Empty releases all of them. Ownership is frozen at begin; changing this list cannot split a sequence already in progress |
| `output.query` | — |
| `output.test_add` | — plugs in a virtual (headless) monitor. Works on any backend: under `--headless` it adds to the virtual desktop, and on a DRM or nested session it brings the virtual-output subsystem up lazily and adds a monitor beside the real ones, whose frame timer drives only the virtual outputs |
| `output.test_remove` | optional `name` (default: the last virtual output, the one furthest right); unplugs a virtual monitor. A real output's name is refused |
| `bind.add` | `chord`, `action` |
| `shell.exec` | `command` — run a shell command on the host, out from under the compositor (the exact line; the compositor runs it through the same `/bin/sh` path a keybinding's `exec` uses). The bridge the bar's widgets use to open a directory or drive the sink through `wpctl` |
| `status.refresh` | — ask the compositor to sample the status bar's numbers again now, rather than waiting for the next tick |
| `status.volume` | `target` (`sink` or `source`), optional `delta` (percentage points, negative to lower), optional `mute` (toggles) — changes the volume and re-samples the bar in that order. `shell.exec`-ing `wpctl` and following it with `status.refresh` is a race the refresh wins, so the bar redraws the old number |
| `input.pointer` | `x`, `y` — move the pointer, in the layout's own coordinates. Everything a real pointer does goes through the same path: the hit test, the focus and the shell's overlays. See below |
| `input.button` | `button` (an evdev code — 272 left, 273 right, 274 middle), optional `pressed` (default true) — press or release a pointer button wherever the pointer is. See below |
| `input.key` | `keycode` (an evdev code — 29 left control, 56 left alt, 34 `g`), optional `pressed` (default true) — press or release a key, through the same filter that decides what a chord means. See below |
| `input.scroll` | `dx`, `dy` — wheel notches on either axis, positive right and up, each defaulting to none and clamped to ±255; a message that names neither is a no-op. Each notch goes out as one detent — fifteen units of axis distance and a hundred and twenty of v120 — the same conversion remote-desktop discrete scroll goes through. See below |
| `config.gaps` | optional `inner`, optional `outer`, optional `smart` — set the window gaps at runtime, as the `gaps` block in the config file. Only the fields given change; the file is not touched. Zero is accepted, a negative value is refused |
| `config.border` | optional `radius`, optional `width`, optional `smart`, optional `animated` (the OLED drift switch, as `border.animated` in the config file) — the same for the `border` block. Read by the compositor as well as the shell, since the client is cropped to the corner the shell draws. Zero is accepted, a negative value is refused |
| `config.wallpaper` | optional `path` (a file or a URL, picture or video; the empty string removes the wallpaper), optional `mode` — set the desktop background at runtime, as `wallpaper` and `wallpaper_mode` in the config file. Only the fields given change; a path that is not there, or an unknown mode, comes back as an `error` and nothing is applied |
| `config.wallpaper_options` | optional `options` (the full replacement options object, as JSON; handed to the extension untouched, absent clears it, which the extension sees as an empty object) — set the selected wallpaper extension's options at runtime, as `wallpaper_options` in the config file. The compositor never reads the object, the extension does: the settings panel draws the extension's own option schema and writes the values back here, the same path `config.wallpaper` uses, and the shell re-applies the extension with them. Nothing is written to disk. The current value is in the `config` event's `wallpaper_options` |
| `config.dark_mode` | optional `enabled` (absent toggles) — what applications are told to draw themselves in, as `dark_mode` in the config file. Not a setting the shell paints: it goes out on the bus as `org.freedesktop.appearance`'s `color-scheme` and the GNOME theme name beside it, and what follows it is every toolkit application on the desk. The same `set_dark` the `appearance toggle` keybinding reaches, with the state named rather than flipped — which is what a switch on a panel needs and a key does not. The current value is in the `config` event's `dark_mode` |
| `config.game_mode` | optional `enabled` (absent toggles) — set game mode at runtime, as `game_mode` in the config file. The compositor only carries the flag: the shell does the work, stripping animations, hiding the bar and pausing the wallpaper drift while it is on, so nothing is repainted here. The current value is in the `config` event's `game_mode` |
| `config.cursor` | optional `hide_after_ms` (a negative value is refused), optional `hide_on_key_press`, optional `hide_on_touch`, optional `theme`, optional `size` (zero is refused), optional `follow_mouse`, optional `follow_mouse_threshold` (a negative value is refused), optional `follow_mouse_shrink` (a negative value is refused), optional `no_warps`, optional `warp_on_change_workspace` (`0` off, `1` on, `2` force; above 2 is refused) — set the cursor, as the `cursor` block in the config file. Only the fields given change; zero hide time is off. A bare `config.cursor` with no fields at all toggles the deadline: on becomes `0` (never hide) and off becomes `2000`. Turning the deadline off while the image is hidden draws it again at once, and arming starts the countdown; a new theme or size reloads the images immediately; the warp policy applies on the next workspace switch; nothing is written to disk. The current value is in the `config` event's `cursor` |
| `config.motion` | optional `enabled`, optional `duration`, optional `slow` (a negative or non-finite value is refused), optional `ease` — set how the shell animates at runtime, as the `motion` block in the config file. The compositor draws no transitions of its own, so this is the pace and the curve the shell lands on `--anim`, `--anim-slow` and `--ease`. Only the fields given change. The current value is in the `config` event's `motion` |
| `config.group` | optional `auto_group` — set how tabbed and stacked containers take new windows at runtime, as the `group` block in the config file. The shell owns the tree; the compositor has none. The current value is in the `config` event's `group` |
| `config.clock` | optional `locale`, optional `hour12`, optional `format` — set the bar clock's locale and format at runtime, as the `clock` block in the config file. Only the fields given change; nothing beyond the type is validated. The current value is in the `config` event's `clock` |
| `config.bar` | optional `mode` — set the top bar's mode at runtime, as `bar` in the config file (`auto` floats the bar while Mod4 is held, `docked` pins it, `hidden` takes it away; the shell decides the rest from the mode name). The current value is in the `config` event's `bar` |
| `config.bar_blur` | optional `enabled` (absent toggles) — set whether the floating `auto` bar blurs the windows behind it, as `bar_blur` in the config file. The blur is a compositor framebuffer effect, so a frame is repainted. The current value is in the `config` event's `bar_blur` |
| `config.bar_widgets` | optional `widgets` (the full replacement list, as JSON, in the file's tagged shape; an empty array clears it) — replace the bar's extra widgets at runtime, as `bar_widgets` in the config file. The status sampler is reconfigured for what the new list draws. When a `bar_items` override is present it keeps its precedence, as in the file. The current value is in the `config` event's `bar_widgets` |
| `config.bar_items` | optional `items` (the full replacement list, as JSON — bare strings are built-in modules and objects are widgets; an empty array draws an empty right side) — override the whole right side of the bar at runtime, as `bar_items` in the config file. The current value is in the `config` event's `bar_items` |
| `config.logo` | optional `enabled` (absent toggles) — show or hide the welcome logo at runtime, as `logo` in the config file. The current value is in the `config` event's `logo` |
| `config.tutorial` | optional `enabled` (absent toggles) — show or hide the first-session tutorial at runtime, as `tutorial` in the config file. The current value is in the `config` event's `tutorial` |
| `config.tiling_mode` | optional `mode` (`manual`, `master-stack`, `spiral`, `bsp` or `grid`; anything else is refused) — set how the tiling tree arranges itself at runtime, as `tiling_mode` in the config file. Carried to the shell rather than acted on. The current value is in the `config` event's `tiling_mode` |
| `config.layout` | optional `layout` (a built-in name, or one a `layout_extensions` script registered; anything else is refused) — set which layout the desktop uses at runtime, as `layout` in the config file. The current value is in the `config` event's `layout` |
| `config.layout_extensions` | optional `extensions` (the full replacement list of `{"name": ..., "url": ...}` objects; an empty list clears the registry) — replace the user layout scripts at runtime, as `layout_extensions` in the config file. If the layout in use then names something no longer registered it falls back to `tiling`, as a reload faced with a typo does. The current value is in the `config` event's `layout_extensions` |
| `config.focus_crosses_outputs` | optional `enabled` (absent toggles) — set whether directional focus may leave the monitor it is on, at runtime, as `focus_crosses_outputs` in the config file. The current value is in the `config` event's `focus_crosses_outputs` |
| `config.osk` | optional `mode` (`auto`, `manual` or `off`; anything else is refused) — set the on-screen keyboard's raising policy at runtime, as `osk` in the config file. Takes effect immediately, including dropping a keyboard pinned open by hand. The current value is in the `config` event's `osk` |
| `config.tray` | optional `enabled` (absent toggles) — set whether the compositor claims the system tray at runtime, as `tray` in the config file. Applied immediately: turning it off releases the bus names and empties the bar. The current value is in the `config` event's `tray` |
| `config.clipboard_history` | optional `limit` — set how many clipboard entries the compositor keeps at runtime, as `clipboard_history` in the config file. Applied immediately: lowering it drops the oldest entries, and zero empties the history. The current value is in the `config` event's `clipboard_history` |
| `config.icon_theme` | optional `theme` — set which icon theme tray and launcher icons resolve against at runtime, as `icon_theme` in the config file. The caches are emptied immediately, which is what installing icons and wanting to see them asks for. The current value is in the `config` event's `icon_theme` |
| `config.theme` | optional `value` (the full replacement theme, as JSON) — replace the desktop theme at runtime, as `theme` in the config file. Taken whole, the way the file's is. The current value is in the `config` event's `theme` |
| `config.rules` | optional `value` (the full replacement rule set, as JSON; an empty array clears it) — replace the window rules at runtime, as `rules` in the config file. Windows still awaiting their resolved capture answer are tightened the same way a reload tightens them; one that already carries an explicit answer keeps it. The current value is in the `config` event's `rules` |
| `config.layer_rules` | optional `rules` (the full replacement rule set, as JSON; an empty array clears it) — replace the layer-shell rules at runtime, as `layer_rules` in the config file. Compiled before anything changes, so a set that does not compile is refused whole. The current value is in the `config` event's `layer_rules` |
| `config.decorations` | optional `mode` (`client` hands the frame back to the application; anything else keeps it here) — set who draws the window frame at runtime, as `decorations` in the config file. The advertised default moves with it. The current value is in the `config` event's `decorations` |
| `config.workspaces` | optional `rules` (the full replacement rule set, as JSON — the file's number-to-rule map; an empty object clears it) — replace the numbered-workspace rules at runtime, as `workspaces` in the config file. Validated the way the file is: one bad workspace degrades to the global inheritance rather than refusing the whole message. The current value is in the `config` event's `workspaces` |
| `config.opacity` | optional `active`, optional `inactive`, optional `fullscreen` (a negative or non-finite value is refused) — set the compositor-side opacity multipliers at runtime, as the `opacity` block in the config file. Multiplied by the shell's per-window opacity at render time, so a frame is repainted. Only the fields given change. The current value is in the `config` event's `opacity` |
| `config.idle` | optional `lock_after`, optional `blank_after`, optional `lock_delay` (a negative value is refused), optional `lock_command` (the empty string takes the external locker away), optional `dim_after` (a negative value is refused), optional `dim_floor` (outside 0–1 is refused) — set when the session locks, when the outputs go dark and when the panel starts to dim, as the `idle` block in the config file. The timers are re-armed: a deadline turned on while the desk has been quiet gets a full period rather than firing on the next tick, and nothing is woken. Only the fields given change. The current value is in the `config` event's `idle` |
| `config.lid` | optional `action` (`ignore`, `lock`, `blank` or `suspend`; anything else is refused) — set what closing the laptop lid does at runtime, as `lid` in the config file. The power worker is started or stopped with it. The current value is in the `config` event's `lid` |
| `config.keyboard` | optional `layout`, `variant`, `options`, `rules`, `model`, `repeat_rate`, `repeat_delay` (a repeat of zero or below is refused) — set the seat's keymap at runtime, as the `keyboard` block in the config file. The keyboard is replaced, which recompiles the keymap; one xkb refuses leaves the old one standing and the message rejected. The empty string takes a field back to the xkb default. Only the fields given change. The current value is in the `config` event's `keyboard` |
| `config.input` | `device` (`vendor:product:name`, or `*` for all; an empty name is refused), and optional `tap`, `tap_drag`, `natural_scroll`, `left_handed`, `middle_emulation`, `disable_while_typing`, `accel_speed` (outside -1 to 1 is refused), `accel_profile` (`adaptive` or `flat`), `click_method` (`button_areas` or `clickfinger`), `scroll_method` (`none`, `two_finger`, `edge` or `on_button_down`), `scroll_factor` (zero is refused), `emulate_discrete_scroll`, `scroll_button` (an evdev button code — the middle button is 274, not X11's 2), `scroll_button_lock`, `drag_3fg` — set libinput settings for one device at runtime, as one entry of the `input` block in the config file. An entry that does not exist yet is created, and the connected devices are reconfigured at once. Only the fields given change. The current value is in the `config` event's `input` |
| `config.notifications` | optional `sound_file`, optional `sound_name` (either blank is silence), optional `history`, optional `dnd` — set what a notification that names no sound of its own sounds like, how many the centre keeps, and whether popups are suppressed by hand, at runtime, as the `notifications` block in the config file. The sound player is re-read and a lowered history drops the oldest entries there and then; `dnd` is drawn by the shell, which is handed it in the re-sent `config`. Only the fields given change. The current value is in the `config` event's `notifications`, and `config.save` writes it to `settings.json` |
| `config.magnify` | optional `step`, optional `max` (a non-finite or non-positive value is refused) — set the screen magnifier's step and ceiling at runtime, as the `magnify` block in the config file. A lowered ceiling below where the screen is brings the picture back down to meet it; the event carries the clamped, effective values. Only the fields given change. The current value is in the `config` event's `magnify` |
| `config.save` | — write the runtime settings down so they survive a restart. Answers with `config.saved`, or an `error`. See below |
| `extensions.query` | — ask for the active discovered user shell extensions (`extensions.list`). Read-only |
| `extensions.reload` | optional `id` — rescan extension directories and broadcast `extensions.changed` with a bumped revision for `id` (or every active extension when omitted), triggering live hot-reload in the shell |
| `config.extensions` | optional `enabled`, optional `hot_reload`, optional `enable[]`, optional `disable[]` — adjust user shell extension policy and live hot-reload at runtime without editing the config file. The effective policy (all four fields) is returned in the `config` event's `extensions` and is written by `config.save` (see below); `dirs` is never changed this way |
| `shell.command` | `command`, optional `args[]` — re-emitted as the `shell.command` *event*; see below |
| `quit` | — |

`shell.command` is the one request that goes the other way. Everything else in
this table is the shell telling the compositor something; this one asks the
shell to act, and it does it by emitting the same `shell.command` event a bound
chord produces — so the shell cannot tell the two apart and needs no code for
it.

It exists because layout is entirely the shell's, and a keypress used to be the
only thing that could reach it. Anything wanting to switch a workspace, move
focus to the next monitor or change the layout model had to be a person
pressing a key, which leaves a benchmark unable to put a window on a chosen
screen and a test unable to drive any of it. `bind.add` is not a substitute: it
binds a chord, and nothing can press one.

The verb is not validated. The shell is the only thing that knows what it
understands — `handleShellCommand` warns about a name it does not recognise and
carries on — so a list here would be a second copy of
`data/shell/commands.js` to keep in step, kept by something with no way to
check it.

Live gesture ownership is decided before any part is delivered. A configured
discrete gesture has first priority, then an exact kind-and-finger-count from
the shell's latest `gesture.capture`, then the focused Wayland client. Thus a
client receives a whole sequence or none of it. A live shell update is
cumulative from `gesture.begin`, not a delta from the previous update; this
makes coalescing updates safe. A declaration changed during a gesture applies
to the next begin only.

`input.pointer`, `input.button`, `input.key` and `input.scroll` are synthetic
input, and they exist for the same reason `shell.command` does: a test that
wants to know whether a notification can be clicked has to be able to click
it, and there is no other way in. They enter the compositor where libinput's
own events do, so what they exercise is what a hand exercises — the hit test,
the focus, the keybinding filter and the shell's overlays, in that order.
`input.scroll` counts notches the way `tray.scroll` does — positive up,
positive right — and turns each into the fifteen units and hundred and twenty
a wheel detent carries, so a scripted scroll reaches a client as the same
event a turned wheel is. Both clamp their counts to ±255 notches at parse
time (`MAX_WHEEL_NOTCHES` in `viewport-ipc`): a physical wheel reports a
handful of detents per event, and an `i32` of notches is a scroll no hand
produced, handed whole to the focused window or to a tray item.

This is not a privilege escalation for an ordinary same-user process. The
socket is 0600 and owned by the user running the session, but 0600 is an owner
check rather than an identity one. A client the compositor did not start, and
whose `/proc/<pid>/exe` is not the compositor binary, is untrusted: it may ask
the read-only queries (`view.query`, `clipboard.query`, `notification.list`,
`output.query`, `extensions.query`) and see public events. Each query is
answered on the connection that asked, never broadcast to the shell or other
subscribers, and private events stay filtered from an untrusted client even
when it asks for them. `apply` refuses every privileged
request —
`shell.exec`, synthetic input, `config.save`, `quit` and the session messages.
`shell.command` is a shell verb (focus, workspaces, layout model), not
arbitrary execution.

While the session is locked, `apply` also refuses what would *act* rather than
read: `shell.exec`, synthetic input, `bind.add`, `ai.login`,
`launcher.launch`, `quit`, `view.close`, `output.configure`, the tray actions
and `notification.action`, plus the four requests that move the keyboard.
The four `input.*` refusals answer the sender with a structured `error` naming
the message (`input.key`, `input.button`, `input.pointer`, `input.scroll`)
instead of dropping silently. `osk.key` is accepted while locked only from a
supervised shell connection (or the in-process page) while the shell-owned lock
screen is drawing — the built-in lock screen's own on-screen keyboard — and
every other sender gets an `osk.key` error; `session.lock.query` answers the
asker with the authoritative `session.lock.state` (`locked`) so a connection
that started mid-lock can find out. Reads, the session's own lock lifecycle
(`session.lock`, `session.lock.query`, `session.lock.drawn`, `session.unlock`)
and the panel setters are still answered, so a lock screen can draw itself and
offer its own bar. The allow list and the reason for each family live beside
the gate in `apply.rs`, and a test walks every `Request` variant so a new one
is classified before it can inherit the hole.

The compositor does trust a reconnection of its own binary: that is how
`viewport msg` works without a token. The check is the executable path, so any
same-user process that can run the compositor binary has the same trust. It is
an authorization for the compositor's own tooling, not an identity, and the
gap is deferred rather than papered over — closing it needs a capability the
peer cannot obtain by running a path. See [Control-socket trust](#control-socket-trust).

### Control-socket trust

Two classifications currently reach the private-event and privileged-request
gates:

* **A supervised shell**, recognised by the pid `SO_PEERCRED` reports and the
  compositor's own child list. A peer cannot choose its pid, so this cannot be
  claimed by saying so.
* **The compositor binary itself**, recognised by canonicalising
  `/proc/<pid>/exe` and comparing it with `current_exe()`. This is how
  `viewport msg` works without a token. A debug build additionally trusts
  `VIEWPORT_IPC_TRUST_EXE` for the integration harness; release builds refuse
  that variable and log the refusal when it is set, so a test run can tell
  which build it is talking to.

The second classification is forgeable **by design**: any same-user process
that executes the compositor binary can present the same path, receive the
private events (`clipboard.history`, `notification.*`, `session.restore`,
`ai.*`) and pass the privileged-request gate. The socket permission says which
user may connect, not which process is the desktop.

The same classification gates the addressing fields on `view.added` in a
`view.query` reply. A trusted client (the supervised shell, the compositor
binary, or client zero) receives each mapped window's placed `rect` and its
native Wayland client `pid`; every untrusted reader receives the older message
with neither field, byte-identical to before they existed. An X11 window's
`pid` is absent even for trusted readers: Xwayland's own pid is the server's,
not the application's, and `_NET_WM_PID` is supplied by the client and is not
proof of process ownership. The `since` diff scope follows the same split — a
sequence issued to one trust scope is not a diff base for the other and falls
back to a full snapshot.

A real fix is a capability rather than a filesystem object: a random token
written to an inherited fd or passed with `SCM_RIGHTS` when the compositor
starts the shell, and required on the connection (or in its first message) for
private events and privileged requests. It is deferred because it changes the
shell launch protocol, `viewport msg`, and every `--subscribe` script — the
current same-executable trust is what keeps those working without a token.
Until it lands, treat 0600 as "same user may connect", not "trusted".

### Testing against the trust gate

The gate has no runtime switch, deliberately: release builds refuse
`VIEWPORT_IPC_TRUST_EXE`, the capability above is deferred rather than
replaced by a second channel, and there is no flag that turns the gate off in
a shipped binary. A release artefact therefore cannot be driven from a
same-user test process that is neither the compositor nor its supervised
shell.

The three suites that need such a process — `output-order`, `output-revert`
and `workspace` — drive the socket from `python3`, so they run against a
debug build and skip (exit 77) against a release one, naming the build they
need. Under CI, where a skip is a failure, the job builds
`target/debug/viewport`; the packaged release binary is not what those three
suites exercise, and cannot be while the refusal stands.

```sh
cargo build --bin viewport
scripts/integration.sh target/debug/viewport   # everything
scripts/integration.sh result/bin/viewport     # those three skip
```

At most sixty-four connections are registered at once. One past that is closed
as soon as it is accepted — before it is given a framer or a slot — because each
connection costs a descriptor, up to a megabyte of buffered input and up to
64 MiB of events it has not read, and a process that opens the socket in a loop
would otherwise spend the very descriptors the Wayland socket needs. The shell
the compositor spawned is exempt, so a squatter cannot keep the desktop from
reconnecting after a restart. `viewport msg` is not: a script that leaves
connections open past the cap is refused, silently from the socket's side, until
it closes some.

The socket is a stream, not a datagram, and the compositor answers on it — so a
one-shot redirect will not do. `scripts/bench-vkcube.sh` opens it from Python
for exactly this reason:

```python
import json, socket
s = socket.socket(socket.AF_UNIX)
s.connect(f"{runtime}/viewport-{display}.sock")
s.sendall(json.dumps(
    {"type": "shell.command", "command": "output.focus", "args": ["right"]}
).encode() + b"\n")
```

### Persistent MCP bridge (`viewport mcp`)

`viewport mcp` is a long-lived stdio MCP server that keeps **one** control-socket
connection open for the whole session instead of spawning `viewport msg` per
message. It is a subcommand of the compositor rather than a separate binary, so
`/proc/<pid>/exe` is the compositor's own executable and the trust model above
classifies it as trusted without a token. `viewport msg` itself is unchanged.

Socket discovery is `viewport msg`'s (`crates/viewport/src/msg/socket.rs`):
`$VIEWPORT_SOCKET`, then `$XDG_RUNTIME_DIR/viewport-$WAYLAND_DISPLAY.sock`, then
the newest private `viewport-*.sock` with `SO_PEERCRED` + `/proc/<pid>/exe`
peer authentication. `--socket PATH` overrides it. The connection is opened
lazily on the first tool that needs it, and the barrier semantics for no-reply
requests are the CLI's: messages are written in order behind
`{"type":"viewport.msg.barrier"}`, and the barrier's own refusal confirms
everything in front of it was handled.

The server exposes one MCP tool, `viewport`, whose `action` is:

| Action | Payload |
| --- | --- |
| `capture` | optional `since` (a previous `snapshot_id` or seq), `elements` (bool, default true; false skips the AT-SPI walk and returns `elements: []`, `elements_omitted: true`), `window` filter (window id, token, or app_id/title substring), `max_elements` (default 256, ceiling 10000), `max_text` (default 4096, ceiling 65536), `depth` (default 16, ceiling 64), and optional `pretty: true` (tool JSON is compact by default). Sends one `view.query` and returns `snapshot_id` (opaque `s` + eight hex digits), `seq`, `full`/`delta`, `focused`, windows as `{id, token, title, app_id, output, rect, pid, focused, minimized, floating, tag?, elements, elements_count, elements_truncated?, elements_code?}`, the `changed` ids and `removed` ids, and an `a11y` summary (`available`, `windows_served`, and `code`/`message` when the AX rung is degraded; `enabled: false` when `elements` was false). A trusted reader gets the `rect` and `pid` card 3 added. `elements` is the window's real AT-SPI tree indexed for the AX rung (see § AT-SPI element tokens); when the bounded walk stops at an element/depth/text limit the window carries `elements_truncated: true` and `elements_count` is the number of elements returned; on the degraded path `elements` is `[]` and capture carries a top-level `code`. `since` sends `view.query` with the mapped seq, so the reply is a delta (`full:false`) unless the compositor's 32-snapshot history has aged it out (then it falls back to a full snapshot honestly). A delta emits only changed windows (compositor `view.added` changes plus a flipped `focused` flag) and `removed` ids; unchanged windows are omitted and their cached `elements` reused instead of re-walking AT-SPI, and an aged-out/unknown id is refused with `stale_snapshot`. |
| `click` | `element` (element token or integer index + `token`) for the background AX rung, or `token` (or `x`/`y`) for seat injection, optional `button` (`left`/`right`/`middle`, default left), optional `capture_after` (boolean or `"summary"`/`"diff"`/`"full"`). With `element`, calls AT-SPI `DoAction` on the accessible (the click/press/activate action) and verifies by re-reading the window tree; `path:"ax"`, `verified`/`effect` from that read-back. Element-path clicks refuse `button`/`x`/`y`, and a string element token refuses a redundant `token`. A window-token click focuses that window with `view.focus` and then injects `input.pointer` + `input.button` press/release through the seat, the same messages `viewport msg` sends (`path:"foreground"`, `verified:false`). With a token alone it clicks the window's placed centre; with a token plus both `x` and `y`, those are window-local pixels from the placed rect's top-left and the click lands at `(rect.x + x, rect.y + y)` (out-of-bounds, non-finite or one-coordinate-only offsets are refused as `invalid_argument`, never silently centred). Raw layout `x`/`y` without a token is `path:"pixel"` and resolves the snapshot window under `(x, y)` to send `view.focus` before the press, so later `type`/`key` reach the clicked window when the snapshot names one. (Synthetic `input.button` enters at the pointer grab rather than the backend's click-to-focus gate, so the explicit focus is what gives the clicked window the keyboard.) |
| `scroll` | `token` or `x`/`y` (not both: `token` with either coordinate is `invalid_argument`), `dx`/`dy` wheel notches (positive right/up), optional `capture_after` (boolean or `"summary"`/`"diff"`/`"full"`). Moves the pointer when a point is named, then sends `input.scroll`; `path:"pixel"`, `verified:false`. `element` and `button` are refused. |
| `type` | `text` (up to 2000 chars; `\n` = Return, `\t` = Tab), optional `element` (AT-SPI `EditableText.InsertText` at the caret, verified by Text read-back, `path:"ax"`), optional `token` (focuses that window and types through `osk.key`, `path:"foreground"`, `verified:false`), optional `capture_after` (boolean or `"summary"`/`"diff"`/`"full"`). A string element token refuses a redundant `token`; element-path type refuses `button`/`x`/`y`, and token/foreground type refuses `x`/`y`/`button`. Seat typing goes through `osk.key` keysyms, the same path `data/shell/osk.js` and the dsh plugin use; shifted characters wrap a real Shift_L press. |
| `key` | `key` (a name like `Return`/`Escape`/`F5`, a single character, or a `+` chord like `ctrl+shift+t`), optional `token`, optional `capture_after` (boolean or `"summary"`/`"diff"`/`"full"`). `element`/`x`/`y`/`button` are refused. Modifiers press in canonical order (ctrl, alt, shift, super), the key taps, modifiers release in reverse; `path:"foreground"` with a token, `path:"pixel"` without, `verified:false`. |
| `set_value` | `value` plus either `element` or `token`, optional `capture_after` (boolean or `"summary"`/`"diff"`/`"full"`). With `element`, writes AT-SPI `Value.CurrentValue` (numbers: sliders/scroll bars/spin buttons) or `EditableText.SetTextContents` (strings: inputs) and reports `path:"ax"`, `verified`/`effect` from the value/text read-back; a string element token refuses a redundant `token`, and `x`/`y`/`button` are refused. With only `token`, the documented foreground fallback focuses the window, selects all with ctrl+a, types the value through `osk.key`, and says `stub` + `path:"foreground"` + `verified:false` in its result rather than pretending to be a widget setter. |
| `move` | `x`, `y`, optional `capture_after` (boolean or `"summary"`/`"diff"`/`"full"`). Pointer motion only; `token`, `element` and `button` are refused. |
| `wait_for` | `events[]` (default `["view.focused"]`; e.g. `view.added`, `view.props`), optional `id`, optional `timeout_ms` (default 2000, max 60000; larger values are refused with `invalid_argument` instead of silently clamped). Watches the same connection's broadcast stream (and the recent-event backlog collected while waiting for replies) and returns `{matched, from_backlog, event, waited_ms}` or `{matched:false, from_backlog:false, timeout:true}`; when several backlog events match, the newest is returned. |
| `run_steps` | `steps[]` of 1–64 `{action, ...}` objects (`click`, `scroll`, `type`, `key`, `set_value`, `move`, `wait_for`). Every step's shape, action, selectors and required fields are validated before any action executes, so a malformed/unsupported/conflicting later step has no earlier side effects; step-level `capture_after` is refused (`invalid_argument`) because run_steps appends one trailing diff `observe` captured with `since` the baseline snapshot. Runs in order, stops at the first runtime failure, and includes the observe. A failed step gives `ok:false`, `failed_step`, the step's `code`, and still includes the observe. More than 64 steps is `invalid_argument`. |
| `screenshot` | Image content (base64 PNG) plus metadata. Optional `output` (alias `screen`) selects one output by name (`grim -o`), optional `window` (a window token or integer id from the latest capture; `window_id` and `token` are accepted as aliases) crops to that window's placed rect (`grim -g`), and optional `scale` in `(0.0, 1.0]` passes grim's image scale factor (`-s`, aspect ratio preserved) for smaller images; with no selector it captures the full desktop. `output` and `window` are mutually exclusive; a stale or unknown window selector is refused before spawn, and a selector-free screenshot opens no control socket. **Documented fallback: grim**, spawned once per image (`grim -t png -`, path from `$VIEWPORT_MCP_GRIM` then `$MCP_VIEWPORT_GRIM` then `grim`). The bridge recovers `XDG_RUNTIME_DIR`/`WAYLAND_DISPLAY` from the compositor's runtime socket names when a service-launched harness has none, as the Node transport did. An in-process wlr-screencopy client would need `wayland-protocols-wlr` as a runtime dependency (today a dev-dependency only), so it is not used here; screenshots alone spawn, capture/actions stay on the persistent socket. |

Tokens (`^s[0-9a-f]{8}:[0-9]+$`, and element tokens
`^s[0-9a-f]{8}:[0-9]+:e[0-9]+$`) are per-window / per-element and per-snapshot:
every new capture — including the `after_capture` a tool call embeds — issues a
fresh `snapshot_id` and expires the previous snapshot's tokens. Acting with an
expired token is refused with `stale_token`; a token whose window is gone is
`no_such_view`; a token whose window has no placed rect is `no_rect`; an
element index outside the captured list is `no_such_element`, unless the
window's element list is empty because the accessibility bridge degraded, in
which case the window's degradation code (`a11y_unavailable`, `a11y_no_app` or
`a11y_no_pid`, etc.) is preserved; a malformed token or invalid click offset
(non-finite, out of the token window's rect, or only one of `x`/`y` with a
token) is `invalid_argument`, as are conflicting/unsupported per-action
selectors. The action is never sent for a refused argument or token.

### AT-SPI element tokens

Each window in `capture` gets an `elements` list minted from its real AT-SPI
tree. The pid comes from the trusted `view.added` `pid` (card 3), never from a
caller; the bridge asks `org.a11y.Bus.GetAddress` on the session bus, connects
to the accessibility bus, reads the registry's root children, and correlates
each application's unique bus name to its Unix pid with
`org.freedesktop.DBus.GetConnectionUnixProcessID` — the same pid→app
correlation cua-driver uses. It then walks the application's window subtree
(matched by the compositor title when an app has several windows) breadth- and
size-bounded (defaults 256 elements, depth 16, text 4096 chars; per-call
`max_elements`/`depth`/`max_text` override them within the hard ceilings),
assigning each accessible an `index` and the token `sXXXXXXXX:ID:eN`. A
truncated walk reports `elements_truncated: true` and `elements_count` (the
number of elements returned) on the window. An element carries `{index, token,
role, name, description?, interfaces, actions?, value?, value_text?, text?,
editable}`. `value` is `org.a11y.atspi.Value.CurrentValue`; `text` is the Text
content of an editable / text element; `actions` are the AT-SPI action names.

Dependency decision: the bridge speaks the `org.a11y.atspi` D-Bus interfaces
directly through the **zbus 6 already in this crate** (portals, Bluetooth)
rather than adding the `atspi` crate (which would pull a second zbus/zvariant
generation and a glib binding stack for what is five interfaces and one
registry lookup). No new crate or `Cargo.lock` dependency is added.
`crates/viewport` is GPL-3.0-or-later; the bridge lives there and nothing from
it is copied into an MIT crate.

The AX rung is background and honest:

- `click(element=...)` selects the element's click/press/activate action
  (`default.activate` for a window; a label's clipboard/selection actions are
  never picked) and calls `org.a11y.atspi.Action.DoAction`. The verdict is
  `verified: true` / `effect: "confirmed"` only when a fresh tree read-back in
  the same window changed; otherwise `verified: false` / `unverifiable`.
- `set_value(element=...)` writes `org.a11y.atspi.Value.CurrentValue` (numeric,
  role slider/scroll bar/spin button/etc.) or
  `org.a11y.atspi.EditableText.SetTextContents` (string, inputs) and compares
  the read-back property/text with what was asked for.
- `type(element=...)` inserts at the caret through
  `org.a11y.atspi.EditableText.InsertText` and compares the read-back text with
  the expected insertion.
- Every action result says which rung served it: `path: "ax"` (AT-SPI,
  background, `verified` only from AX read-back), `path: "foreground"` (window
  token focused the window and injected seat input, `verified: false`), or
  `path: "pixel"` (raw seat injection at coordinates, `verified: false`).
  `effect` on the seat rungs remains derived from focus metadata, with a
  separate `focus` verdict described below.

Fallback ladder (structured, never a hang):

- No session bus / no `org.a11y.Bus` / accessibility bus unreachable: capture
  still returns `ok: true` and the window-rect tokens, with each window's
  `elements: []`, `elements_code: "a11y_unavailable"`, the `a11y.available:
  false` summary, and a top-level `code: "a11y_unavailable"`. The pixel /
  foreground rung is still offered. AX actions refuse with `a11y_unavailable`
  (message names the fallback).
- A11y bus reachable but no registered application owns the window's pid
  (toolkit accessibility off, or an XWayland app without an AT-SPI bridge):
  `elements: []`, `elements_code: "a11y_no_app"`, top-level `code` when no
  window was served; window-rect tokens still work (card 6 shape).
- An element with no activation action / not editable / not settable refuses
  with `a11y_no_action`, `a11y_not_editable`, or `a11y_not_settable` and names
  the fallback rung; a D-Bus refusal is `a11y_action_refused`. Calling with an
  element token from an earlier snapshot is `stale_token`; an index outside the
  captured list is `no_such_element`, but when the list is empty because the
  AX rung degraded the window's `elements_code` (`a11y_unavailable`,
  `a11y_no_app`, `a11y_no_pid`, ...) is returned instead.

Headless verification environment (nixos-server has no live desktop; the test
`crates/viewport/tests/mcp_atspi.rs` starts all of this itself):

```sh
# short private runtime dir: the a11y bus socket lives inside it
RUNTIME=$(mktemp -d /tmp/vpaXXXXXX); chmod 700 "$RUNTIME"
ATSPI=$(nix build --no-link --print-out-paths nixpkgs#at-spi2-core | tail -1)
unset WAYLAND_DISPLAY DISPLAY NO_AT_BRIDGE
export XDG_RUNTIME_DIR="$RUNTIME"
export XDG_DATA_DIRS="$ATSPI/share:${XDG_DATA_DIRS:-}"
# Force dbus-daemon for the accessibility bus launcher: under dbus-broker the
# launcher's activation of org.a11y.atspi.Registry fails ("unit failed").
export ATSPI_DBUS_IMPLEMENTATION=dbus-daemon
# private session bus (tests/private-session.conf has no host activation)
dbus-daemon --config-file tests/private-session.conf --nofork --print-address &
export DBUS_SESSION_BUS_ADDRESS=<printed address>
"$ATSPI/libexec/at-spi-bus-launcher" --launch-immediately &
viewport --headless --width 1280 --height 720 &
export WAYLAND_DISPLAY=wayland-1
GDK_BACKEND=wayland GTK_A11Y=atspi <gtk4 fixture> &
```

`at-spi2-core` is only a runtime dependency (launcher/registry), not a
Viewport build input; `pkg-config gtk4` (already in `nix develop .#rust`) is
needed to compile the test fixture. The test prints `skipped:` where the
launcher or GTK4 dev files are absent, like the other headless suites.

Every input action can ask for `capture_after`. Boolean `true` (and the explicit
`"diff"` string) runs a delta `view.query` with `since` the snapshot the action
started from and puts it under `after_capture`. `"summary"` is a lightweight
metadata-only delta (`summary: true`, window cards without `elements`),
`"full"` embeds a full capture, and `false`/absent skips the after-capture. The
`focus` object and `effect` verdict are derived from that capture and kept
separate: `focus` reports `{target, before, after, changed, verdict}` where
`verdict` is `changed`, `already_focused`, `focus_lost`, `suspected_noop` or
`unverifiable`; `effect` is `confirmed` only when focus actually changed to
the target. An already-focused target leaves `effect: "unverifiable"` rather
than falsely confirming a no-op, a missing after-capture leaves it
`unverifiable` (and actions window metadata cannot confirm, such as a wheel
turn, stay `unverifiable`), and `suspected_noop` means the after-capture shows
the expected focus change did not happen.

**Locked sessions** are refused as a structured `session_locked` code, not a
hang or a silent no-op. The compositor now answers `input.*` while locked with a
structured `error`, and the bridge also watches `session.lock` / `session.unlock`
broadcasts on its connection, draining queued broadcasts before acting. Because
a connection made after a lock has already started receives no lock edge, the
bridge asks the compositor's authoritative state with `session.lock.query` on
every action check (and resets its observed state on connect/reconnect); the
answer is `session.lock.state.locked`. Reads (`capture`, `wait_for`) still work
while locked; mutating actions return `session_locked`. `osk.key` while locked
is only accepted from the shell connection that draws the built-in lock screen,
so the bridge's `type`/`key`/`set_value` seat fallback and `viewport msg` cannot
reach the lock-screen password field; an unmap-able keysym (for example one the
active non-US layout does not produce) comes back as a compositor `osk.key`
error rather than `ok: true` with nothing injected.

Structured failure codes are `invalid_argument`, `stale_token`,
`stale_snapshot`, `no_such_view`, `no_such_element`, `no_rect`,
`session_locked`, `unsupported_action`, `compositor_unavailable`,
`socket_refused`, `compositor_disconnected`, `refused` (with the compositor's
own context and message), `timeout`, `protocol_error`, `screenshot_failed`,
`unknown_tool`, and the AT-SPI codes `a11y_unavailable`, `a11y_no_app`,
`a11y_no_pid`, `a11y_no_action`, `a11y_not_editable`, `a11y_not_settable` and
`a11y_action_refused`.

### Bridge efficiency (measured)

`scripts/bench-cua-mcp.py` runs the same headless scripted task — capture →
click the GTK4 fixture's button → type `bench` into its entry → capture_after
— against the Node `mcp-viewport` server (one `grim` per screenshot and one
`viewport msg` per control message), the persistent bridge, and the
bridge+AT-SPI element rung, on `nixos-server` with 5 fresh-fixture runs per
path. The full harness output, per-step medians and method are in
`docs/cua-efficiency-benchmark.md`; the design comparison to cua-driver is in
`docs/cua-model-comparison.md`. Measured (median wall time; spawns counted by
wrappers around the real clients):

| Path | MCP tool calls | Bridge round-trips | `viewport msg` spawns | `grim` spawns | Wall time | Image bytes | Text/JSON bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Node `mcp-viewport` | 5 | 0 | 16 | 2 | 423.0 ms | 62357 | 427 |
| `viewport mcp` bridge | 5 | 5 | 0 | 0 | 7.4 ms | 0 | 2308 |
| bridge + AT-SPI | 4 | 4 | 0 | 0 | 930.6 ms | 0 | 72738 |

The bridge turns 18 child processes into 0 for the scripted task (16 →
0 `viewport msg` spawns), at 7.4 ms against the Node path's 423.0 ms. A
bridge `capture` returns the structured snapshot and no image bytes; a
`screenshot` still spawns `grim` once (measured ~31.8 KB / 1 spawn), so
substituting screenshots for both capture steps gives 2 `grim` spawns on the
bridge versus 18 total (2 `grim` + 16 `viewport msg`) on the Node path. The
AT-SPI rung also spawns 0 but is slower on this fixture (930.6 ms) because
each capture walks the real 56-element GTK accessibility tree over D-Bus and
each AX action compares a fresh read-back tree; it is the background/occluded
input rung, not a faster seat.

A member of the wrong type refuses the whole message: serde cannot apply
part of a body, so nothing in it reaches a handler and the `error` names the
type and says which member did not fit — `view.focus: invalid type: string
"seven", expected u32`. That complaint is truncated to 512 bytes plus `…`
when the value it quotes is longer, so the reply and the log line carry what
was wrong and with what, not a member-sized echo of the body.
Absence is the only thing that takes a documented
default. An unknown message type, or one whose `type` is missing or not a
string, is answered with an `error` — to the socket client that sent it, or to
the page when it came from there. An unknown type is named in that `error`'s
context and message, truncated to 64 bytes plus `…` when the name is longer:
the longest name either side dispatches is 28 bytes, so every real type is
still named in full, and a client cannot make the compositor echo an
arbitrarily long string back at itself (or into its log) with every refused
message.

`output.configure` checks what it can before it commits: a scale of zero or
less is refused, the last output left on cannot be turned off, and a mode is
matched against the ones the connector advertised before a custom modeline is
programmed. A mode that matches nothing and carries no rate to build a custom
one from (`999x999@0`) is refused as well: it used to report success, change
nothing, and arm the countdown below for a desktop that had not moved — so the
whole message is refused, and a position or scale beside it is not applied
either. That is not the same as knowing the picture will come back, and
nothing is — so a configuration that commits is provisional: it reverts after
twelve seconds unless an `output.confirm` arrives, because a wrong mode blanks
the very screen you would need in order to undo it. `output.revert` is the same
undo asked for early, for the case where the screen did come back and can be
seen to be wrong.

`mirror` names a physical source output; the empty string detaches the sink.
The source remains the only logical desktop, workspace and input rectangle.
The sink stays a physical head in `output.layout`, with `role: "mirror-sink"`
and `mirror_source`, but the shell creates no desktop for it. Self mirrors,
missing heads, chains/cycles and cross-GPU pairs are refused. This first renderer
path requires source and sink to have the same transformed physical mode and
scale; configure those first, then mirror them. Mode, scale, transform and
power (`enabled`) changes to an attached group require detaching it first — a
sink's own power cannot be changed while it follows a source, because it has
no layout position and no `wl_output` global of its own to come back to. The
sink is rendered from the source's real scene into its own CRTC, transform and
colour target; no overlapping fake layout rectangle is created. If a source
disappears or is disabled, the lexicographically first surviving sink is
promoted and remaining sinks follow it.

`vrr` is per physical target. `off` never enables VRR, `always` requests it,
`fullscreen` requests it only while the source desktop has a fullscreen window,
and `game-or-video` follows the committed `wp_content_type_v1` value `game` or
`video`. Missing content metadata is conservatively off. `OutputInfo.vrr` is
configured policy and `vrr_effective` is KMS state. Legacy global
`adaptive_sync: false/true` supplies the `off`/`always` default; a per-output
`vrr` wins. The legacy request field still maps to `off`/`always`.

Provisional means the four fields that can leave you unable to read the screen
— `mode`, `scale`, `transform` and `enabled` — and not `x`/`y`: a monitor moved
in the layout is still showing what it was showing, so dragging one about does
not raise a question. Two changes inside the same window are one change as far
as undoing goes, and what they go back to is the state from before the first of
them — which is what a panel setting a mode and then a scale means by it.

The config file's own `outputs` block is exempt: it is replayed through the
same path at startup and on reload, and nobody is sitting in front of a
confirmation dialog then, so a countdown there would simply undo the file
twelve seconds in.

### Saving the runtime settings

Every `config.*` setter above — `config.gaps` through `config.magnify` —
deliberately does not touch the disk: that is what makes them safe for a
wallpaper cycler and for trying a value out. `config.save` is the other half:
it writes what is currently set into `settings.json` beside the config file,
and that file is applied *over* the config file at the next start and at every
reload.

```console
$ viewport msg -t config.gaps --inner 16
$ viewport msg -t config.save
{"type":"config.saved","path":"/home/me/.config/viewport/settings.json"}
```

The config file itself is never rewritten, which is the whole reason the
overlay exists: it is hand-written JSONC and no round trip through a JSON
parser keeps its comments or its formatting. Delete `settings.json`, or a line
out of it, to put the config file back in charge of that key.

What is written: `dark_mode`, `wallpaper`, `wallpaper_mode`,
`wallpaper_options`, `game_mode`, `gaps`, `border`,
`cursor`, `motion`, `group`, `clock`, `bar`, `bar_blur`, `bar_widgets`,
`bar_items`, `logo`, `tutorial`, `tiling_mode`, `layout`, `layout_extensions`,
`focus_crosses_outputs`, `osk`, `tray`, `clipboard_history`, `icon_theme`,
`theme`, `rules`, `layer_rules`, `decorations`, `workspaces`, `opacity`,
`idle`, `lid`, `keyboard`, `input`, `notifications`, `magnify`, `extensions`, and
an `outputs` entry for each monitor that an `output.configure` has named
this session. Only those monitors — saving every head would freeze whatever
mode the backend happened to pick for a screen nobody has an opinion about.
One thing does not survive the trip by design: an `ai` bar widget's
credential env names do not cross back from the compositor's copy of the
list, so a saved `ai` widget reads its provider's default env name again.
The saved `extensions` policy is the effective one (`enabled`, `hot_reload`,
`enable`, `disable`), never `dirs`: the file's own scan directories stand,
so a runtime disable survives the restart instead of silently reverting.
See `docs/configuration.md` for the file and the ordering, and
`crates/viewport/src/settings.rs` for the reasoning.

### Drawing in front of the windows

Everything the shell paints is *underneath* every client surface: the shell is
one buffer spanning the layout, and each window is a hole in it. That is what
makes the design work — the browser computes the layout and the compositor
paints real clients into the rectangles it measures — and it has one
consequence worth knowing before drawing anything that overlaps a window.

A tiled border is never noticed, because it falls in the gap between two
windows where there is no surface to cover it. A floating window's border lands
*inside* the window beneath it, where that client's surface covers it, and a
floating window drawn that way has no border at all. A dialog the shell puts up
over the desktop is the same thing at full size.

Two messages name the pieces that have to be in front, and the compositor draws
that part of the shell's buffer a second time, above the windows:

- `frame` on `view.layout` — the frame around one window, drawn immediately
  above *that* window, so two floating windows keep their real stacking. Send
  it for a floating window and leave it off a tiled one, which needs nothing.
  The compositor draws the four sides and not the middle: the middle of a
  frame is the desktop's own background in the buffer — `.viewport` has no
  background, but the wallpaper behind it does — and drawing it over the client
  turns the window into a block of wallpaper. A rounded frame gets its four
  corners as well, drawn *below* that window instead of above it: the curve of
  the border crosses inside the client's rectangle, where the sides stop, and
  the client covers the part of each corner square it actually fills.
- `floating` on `view.layout` — that this window is floating rather than tiled.
  Layout is the shell's, but the *stack* is the compositor's: it is what the
  renderer draws from and what a click is tested against, and focusing a window
  raises it. Without the flag, focusing a tiled window puts it over the dialog
  that was deliberately placed on top, where it is not merely hidden but
  unclickable. Sent as `true` for a floating window and left off a tiled one;
  absent means tiled. Floating windows keep their order among themselves, and
  an X11 menu or tooltip still sits above all of them.
- `shell.overlay` — everything else that floats: a notification, a bar that is
  not docked, the screen-share chooser. It carries the whole list every time
  rather than one rectangle, because several can be up at once and a message
  that named one would take the others down. An empty list says nothing floats
  now. `screencast.rect` is the older single-rectangle form and still works.

Keep the rectangles tight, and send a fresh list the moment an element goes
away. They are not only about drawing: **a rectangle named here takes the
pointer too.** Inside one, the compositor reports no client under the pointer,
so the click goes to the shell — which is what makes a notification's close
button work, and what makes a stale or oversized rectangle swallow clicks meant
for the window beneath it. The shipped shell measures each element with
`getBoundingClientRect` and drops the entry when the element is gone or has
collapsed to nothing; anything else risks a region that is invisible and still
eating input.

`passthrough: true` on a rectangle asks for the drawing without the pointer:
it is composited in front, and a click inside it is still tested against the
windows underneath. The shipped shell uses it for one thing, the bar under
`bar: "auto"`. That bar is revealed by holding Mod4 — and Mod4 is the modifier
every window gesture is on, so while it is visible it is guaranteed to be
under a Mod4+click. Taking the pointer there meant a window dragged up beneath
the bar could no longer be focused, moved or resized, and the click panned the
canvas instead. It gives up nothing: the compositor keeps a Mod4+click for the
gesture and never forwards it to the shell, so a bar in this mode could not
have used those clicks anyway.

A rectangle belonging to a monitor is the case to watch. The shipped shell
keys them per output — `notifications:DP-1`, `bar:DP-1` — and reports them by
walking the outputs it has, so an output that goes is an output whose last
rectangle is never revisited. A page that does the same has to clear those
entries when `output.layout` stops naming a monitor, because a DisplayPort
screen coming back from DPMS drops and reconnects: without it, a notification
that was up when the screens slept comes back as a rectangle of shell drawn
over the windows that nothing on screen accounts for and no click can dismiss.
The compositor clears the whole list on its side when the desktop page's
toplevel goes away, so a crash or a reload does not leave the *next* page
wearing the last one's rectangles.

That applies to focus as well as to clicks. Clicking an overlay does not raise
or focus the window behind it, and `Mod4`-dragging inside one does not drag
that window — the click never reached it, so neither should its consequences.
Asking for something by name is unaffected: a binding on `shell output.focus`
still works, because it is not a click landing anywhere.

What it does take is the keyboard. A press on an overlay gives the keyboard to
the page, which is what makes a click into the launcher's input mean typing —
and `keep_focus: true` is the one overlay that asks it not to. The on-screen
keyboard is why: its keys are typed into whatever holds the keyboard at the
moment, so a press on its panel that took the keyboard for the page would type
into the page and cancel the text-input the keyboard is raised for. A flagged
rectangle takes the press and leaves every focus where it was. It counts only
on a rectangle that is not `passthrough` — there the press belongs to the
window behind, and that window is where the keyboard should go.

Before this, input and drawing disagreed. A notification was painted on top and
every click went through it to whatever was underneath, so its close button did
nothing unless the notification happened to land on empty desktop.

A window is a real Wayland surface, so nothing the shell draws can crop it —
CSS `overflow` bounds the shell's own painting and no more. `clip` on
`view.layout` is how a window is cropped to the part of it that is on its
output, which is what keeps a column scrolled off the left of one monitor from
being drawn on the monitor beside it. Only the surface is clipped, never the
container: a popup is entitled to extend past the window it belongs to.

## Writing a shell

Style the frame however you like; leave the hole alone.

```css
.viewport { background: transparent; }  /* the compositor paints here */
```

```js
const rect = viewportEl.getBoundingClientRect();
send({ type: 'view.layout', id,
       x: Math.round(rect.left),  y: Math.round(rect.top),
       width: Math.round(rect.width), height: Math.round(rect.height) });
```

Measure with a `ResizeObserver` rather than pushing rects when you think
something moved — CSS transitions, font loading and ancestor reflows all change
that rect without firing anything you can subscribe to. `data/shell/` is a
working reference.

## Remembering the layout

Restarting the compositor kills every client with it — they are its clients,
and nothing survives that. So what is preserved is not the session but the
*places* in it: the tree is written down with each window replaced by the
application that was in it, and as those applications come back they are put
where they were rather than piling up in the order they happen to start. Which
matters most when the compositor is the thing being worked on.

A remembered place is an ordinary leaf whose id is negative. No real window has
one, so every walk of the tree skips it and the renderers already drop leaves
with no window — the structure, the column widths and the weights survive
without a second representation to keep in step. A place nothing comes back for
is dropped after 45 seconds, long enough for a browser restoring its own
session and short enough that a workspace is not permanently shaped around
something that is gone.

The state is stored in `$XDG_STATE_HOME/viewport/session-<display>.json`, one
file per compositor instance, named for the Wayland display socket it is
listening on (`wayland-1`, `wayland-2`, …). A second compositor of the same
user — a nested one, started inside the session — has its own file rather than
writing over the desktop's arrangement the first time one of its windows moves.
Each file is written through a temporary file named for the process doing the
write and renamed into place, so a compositor that dies mid-write leaves the
previous layout intact rather than half of a new one, and two instances cannot
remove each other's staged file between that write and its rename.

The layout a save replaces is moved aside to the `.bak` beside that file first,
one generation deep, because a document can be complete and still describe
nothing: a page that lost track of its windows writes
`{"version":1,"workspaces":{}}`, that parses, and no amount of shape checking
here can tell it from a desktop the user emptied on purpose. The backup is the
recourse, and it is also what loads when the primary is not a layout at all —
cut off by a crash, half edited by hand, replaced with something that is not a
file — or is missing after a crash between the two renames. Deleting both files
is how a desktop starts empty. Its contents are the shell's own format: the
compositor stores and returns the blob without
interpreting it, because the layout model belongs to the shell and the
compositor should not gain an opinion about workspaces just to store them. It
does insist the blob be a complete JSON object carrying a top-level `version`
of `1` — the header every version of the format has in common, and the one
thing a page that never built a layout cannot fake. `workspaces` and everything
under it is neither required nor read here; a blob whose workspace tree the
shell will not restore is refused by the shell when it reads the file back. An
empty, truncated, header-less or wrong-version document is not a layout, and a
save carrying one is refused with the previous layout kept, rather than writing
over the last good arrangement.

Restoring only happens into an empty session — restoring over windows that are
already open would move them somewhere they were never asked to be — and the
shell asks for it before replaying its windows, so the places exist before the
windows that fill them arrive.

### Logging

`VIEWPORT_LOG=debug` mirrors the shell's console into the compositor log.
Without it a JavaScript error in the shell is completely silent, so it is
worth leaving on when diagnosing the shell.

`VIEWPORT_LOG=trace` is the expensive tier: every placement, clip and scale, which during
an animation is one line per window per frame. That is formatted I/O inside the
layout path and a log that grows by megabytes a minute, so it is separate. Pass
it when chasing a geometry bug and not otherwise. (There are no `--debug` or
`--trace` flags; `OPTIONS` in `crates/viewport/src/main.rs` has neither, and an
unknown `--*` flag is only warned about and ignored.)

### Overview

`Mod4+o` shows every workspace at once. Each thumbnail contains the workspace's
real tree — the same renderer, at output size, scaled down — so a miniature *is*
the layout rather than a picture of it.

The windows inside are real surfaces, and they are drawn shrunk rather than
resized: a thumbnail is smaller than many windows' minimum size, so asking
clients to resize would be refused about as often as it was honoured, and
slow when it wasn't. `view.layout` carries the window's real size plus a
`scale`, and the compositor scales the buffers the client already produced.

The scale is a transform on the render element rather than a property written
into the client's surface: `render.rs` wraps the cropped window element in
Smithay's `RescaleRenderElement` about the window's own corner, rebuilt from
the frame's data every frame. A client commit therefore cannot undo it — the
commit replaces the buffer the element draws and the transform applies to
whatever is there — and a window painting through subsurfaces scales with its
toplevel, because the element is the whole surface tree.

Crop and scale are composed in that order, crop first, because the shell sends
the clip in the window's own unscaled coordinates: that is the only space the
client's buffer means anything in. A hit test inverts the same transform with
`unscale_about` in `state.rs`, so a click on a miniature is asked about the
point the client would have been at full size.

The stored scale is also cleared on every window when the overview closes
rather than waiting for the shell to send each one a new rect: a window whose
rect has not changed gets no message, and an idle window never repaints, so it
would keep the overview's size until something made it draw again.

Input is routed to the shell for the duration (`shell.overview`), because a
click on a miniature means "take me there" rather than reaching the client
underneath. That routing is also what makes dragging possible: press a window
and release it over another thumbnail to move it to that workspace, or release
it where it started to go there. The overview stays open after a move, so
several windows can be arranged in one visit.

Visibility works differently while it is up. A window is normally on screen
only if some monitor is displaying its workspace; the overview draws every
workspace at once, including the ones no monitor is showing, so there the
thumbnail's own render is the whole answer. Without that exception a window on
an off-screen workspace stayed hidden and its thumbnail came out labelled
empty.

Every workspace is shown, not only the occupied ones — an overview is how you
get somewhere, and an empty workspace has to be visible to be a target. They are
dealt out across the monitors rather than crowded onto one: a window element
exists once in the DOM, so a workspace can only be drawn on one screen, and
rendering all of them everywhere would have each grid steal the windows from the
last. Each output keeps the workspace it was already showing.

### Animation

Window frames are DOM, so moving and resizing them animates in CSS and costs
the compositor nothing. What does not come free is the window's *contents*: a
real surface drawn at whatever rect the compositor was last told. Sampling
geometry once after a relayout would slide the frame smoothly and snap the
contents straight to the destination — worse than not animating at all.

So the shell resamples every window's rect each frame until the layout stops
moving, self-terminating a few idle frames later rather than listening for
`transitionend`, which is unreliable while dragging. Two things keep the cost
down: the compositor skips the client reconfigure when only the position
changed, so a window sliding across the screen never asks its client to resize;
and drags set a class that disables the transition, because interpolating
toward a pointer lags it by the whole duration.

Fading a window in cannot be done in CSS for the same reason, so it is tweened
in the shell and sent as `view.opacity`, which the compositor applies to the
surface itself. `prefers-reduced-motion` disables all of it. Compositor opacity
policy and the stable `view.opacity_rule` value multiply this animation channel;
they never overwrite it.

Switching workspace is the one moment where nothing moves and everything
changes: one set of windows is replaced by another between two frames, so there
is no motion to interpolate. The arriving windows are faded in through the same
`view.opacity` tween. Only the arrivals — fading the departures out would mean
keeping them rendered after their workspace stopped being the one on screen,
and two workspaces' windows visible at once looks worse than a switch that is
merely quick. It is the difference against what was on screen before, not every
window on the destination, so a window the two workspaces share stays put
instead of blinking.

Closing a window hands focus to its neighbour rather than to whatever is first
on the workspace, and the two layouts want different neighbours. In the strip it
is the column to the left — the strip has a direction, and being dropped at its
start after closing something in the middle means scrolling back to where you
were. In a tiling tree it is whatever shared a container with it: the split it
was part of, which is what "the parent" amounts to. A window stacked in the
same column comes before either, since closing one of a pair should not move you
to a different column. The choice is made before the window is removed, because
afterwards the tree has collapsed around the hole and nothing records where it
was.

A window takes focus when it opens, however it was launched. `replay` marks the
copies sent when the shell reloads or asks for the window list — those describe
windows that have been open for a while, and focusing on every `view.added`
would move focus to whichever window came last in the list every time the shell
reloaded, which is every time it is edited. The other exception is a window a
rule deliberately placed on another workspace: that was an instruction to leave
it there, not to be taken there.

### Reporting a problem

```sh
./scripts/collect-report.sh
```

Writes one file with the log and the facts needed to read it: which commit,
which renderer, which GPU and connectors, and what the config actually
contained. A log on its own rarely settles anything, because the same line
means different things on different hardware or against a different build —
and "which binary was running" is usually the first question, since an
installed copy and a checkout build diverge the moment one is ahead.

Long logs are trimmed to their ends. A failure shows up either where it started
or where everything stopped; the middle of a long run is frame timing. Nothing
is uploaded — it is a plain file, worth reading before sending on.

### Testing the shell

The layout engine lives in `data/shell/`, and running it under a headless
compositor proves nothing: the web view renders, but nothing drives the layout,
so a broken tree looks exactly like a working one. `tests/shell.test.js` stubs
the DOM far enough to run the real file unmodified and checks structure — four
windows make four columns, consume and expel are inverses, a tabbed container
shows exactly one window and it is the focused one.

```sh
timeout 20 node tests/shell.test.js data/shell tiling
timeout 20 node tests/shell.test.js data/shell scrolling
```

`timeout` because the shell sets a live-reload interval and so never exits.

### Testing window capture

Whether a shared window really is that window can only be answered from
outside, by a client that asks for one and looks at what comes back. Every
symptom of the broken version had to be reported by a person sharing a window
in a browser, and every wrong guess cost them their session.

```sh
scripts/integration.sh target/debug/viewport
```

That starts the compositor headless, opens a window painted one colour inside
its window geometry and another in the decoration margin around it, captures
it, and checks every pixel. Anything from a neighbouring window, the shell
behind, or the margin outside shows up as a colour that does not belong, with
coordinates. It runs in both layouts; the scrolling one crowds the window under
test to the edge of a strip that is being laid out again on every frame.

`tests/capture-client.c` says what each check is for, including the one that
does not currently fail against the broken code and why it is still there.

Outputs come up at whatever mode the display says it prefers. That is the right
default — it is the timing the manufacturer chose — but it is not always the
fastest, since plenty of high-refresh monitors nominate a 60Hz timing and
running a 240Hz panel at a quarter of its rate is easy to miss. So it can be
overridden per output:

```jsonc
"outputs": {
  "*":    { "max_refresh": true },              // fastest at the preferred size
  "DP-3": { "mode": "2560x1440@239.760" }       // or name one outright
}
```

`max_refresh` only maximises the refresh rate: the highest refresh overall may
belong to a lower resolution, and a sharper picture is worth more than a faster
one. A named `mode` may leave the refresh off to match on resolution alone. An
exact output name beats `"*"` whichever order they appear in.

The chosen mode is logged at startup with its refresh rate, which the line used
to omit — the omission is how a monitor sits at 60Hz unnoticed. Applied when an
output appears; `output.configure` or any `wlr-output-management` client
changes it afterwards.


## Workspaces

Workspaces are the shell's. The compositor does not create them, name them or
switch them, and until `workspace.list` arrives it does not know they exist —
which is why `ext_workspace_manager_v1` on a fresh session publishes an empty
world rather than a wrong one.

The shell sends the whole list whenever it changes:

```json
{"type":"workspace.list","workspaces":[
  {"id":"1","name":"one","output":"DP-1","active":true},
  {"id":"2","name":"two","output":"DP-1"},
  {"id":"3","name":"three","output":"DP-3","active":true,"urgent":true}]}
```

`id` is the shell's own and has to be stable for the life of the workspace: it
goes out as `ext_workspace_handle_v1.id`, which is how a bar tells one
workspace from another across its own restart. `output` names the screen, and
becomes the group the workspace sits in; a workspace with no output is in no
group, which the protocol allows. Whole rather than a diff, because the shell
already has the list and reconciling two halves of one is how they drift.

Requests come back the other way. A bar that clicks a workspace produces:

```json
{"type":"workspace.request","action":"activate","id":"2"}
```

and the shell does whatever that means to it — nothing has happened in the
compositor yet. Whatever the shell decides shows up in the next
`workspace.list`, which is what the bar redraws from. A shell that ignores
these messages publishes a list that cannot be changed from outside, which is
an honest description of a shell that has not implemented them.

`create` carries `name` and `output` instead of `id`, because the workspace it
asks for does not exist yet. `assign` carries both `id` and the `output` to
move it to.

### What the shipped shell does

`data/shell/outputs.js` publishes the list from `relayoutAll()`, which is where
everything that can change a workspace ends up — a switch, a window opening, the
last one on a workspace closing — and sends only when the list differs from the
one last sent. Workspace IDs are positive numbers represented as strings. The
traditional 1 through 9 exist initially; larger IDs are allocated or created
lazily. Names default to the ID but may differ for a workspace created through
`ext-workspace-v1`. The catalog, including empty workspaces, is the same list
the bar draws and is limited to 512 entries.

`output` is the monitor showing it, or the one that showed it last. Nothing in
the shell needs that second half — a workspace goes wherever it is asked for —
but every workspace has to name a screen or a bar has no group to draw it in.

`activate` and `assign` mean "show this workspace", on the monitor already
showing it or on the one named. `create` allocates the lowest free positive ID,
keeps the requested name and output home, and publishes the empty workspace.
`remove` succeeds only for an empty inactive workspace. `deactivate` is a no-op
because every enabled monitor always shows one workspace.

### Watching it from outside

To see what a bar sees:

```sh
cargo run -p viewport --example workspaces
cargo run -p viewport --example workspaces -- --activate 2
```

Waybar reads this through its `ext/workspaces` module. Its `sway/workspaces` and
`hyprland/workspaces` modules speak those compositors' own IPC sockets and find
nothing here, so a bar configured with one of those shows no workspaces at all
whatever the compositor publishes:

```json
"modules-left": ["ext/workspaces"],
"ext/workspaces": { "all-outputs": true, "format": "{name}" }
```
