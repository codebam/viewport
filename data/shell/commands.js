/* SPDX-License-Identifier: MIT
 *
 * Commands from the compositor, and the inbound message loop.
 *
 * Loaded last: the bottom of this file asks the compositor for the state the
 * shell starts from, and everything that handles the answer has to exist by
 * then.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */
/* ------------------------------------------------------------------------
 * Commands forwarded from the compositor
 * --------------------------------------------------------------------- */

/* One word quoted for /bin/sh.
 *
 * A URL interpolated into a shell line has to be quoted for the shell and not
 * for JSON: JSON.stringify leaves `$`, backticks and backslashes alone, and
 * `$(...)` is expanded inside double quotes. Single quotes are the one quoting
 * the shell cannot misread; a quote inside is closed, escaped and reopened. */
function shQuote(word) {
  return `'${String(word).replace(/'/g, "'\\''")}'`;
}

function handleShellCommand(command, args) {
  const arg = args[0];
  const n = Number(arg);

  switch (command) {
    case 'workspace.switch':
      clearSelection();
      if (Number.isFinite(n)) switchWorkspace(activeOutputName(), n);
      break;
    case 'workspace.back':
      clearSelection();
      workspaceBack(activeOutputName());
      break;
    case 'workspace.next':
      clearSelection();
      stepWorkspace(activeOutputName(), 1);
      break;
    case 'workspace.prev':
      clearSelection();
      stepWorkspace(activeOutputName(), -1);
      break;
    case 'workspace.move':
      if (Number.isFinite(n)) moveToWorkspace(n);
      break;
    case 'window.fullscreen':
      toggleFullscreen();
      break;
    case 'window.maximized':
      toggleMaximized();
      break;
    case 'window.minimized':
      toggleMinimized();
      break;
    case 'window.pseudotile.toggle':
      togglePseudotile(focusedId);
      break;
    /* The default special, by the name every config and chord already uses. */
    case 'scratchpad.toggle':
      toggleSpecial('scratchpad', arg || null);
      break;
    case 'scratchpad.move':
      moveToSpecial('scratchpad');
      break;
    /* A named special — Hyprland's `special:NAME`. `toggle` shows it as an
       overlay on the active output or hides it again; `move` sends the focused
       window there, where it starts hidden like the scratchpad. */
    case 'special.toggle':
      if (arg) toggleSpecial(arg, null);
      break;
    case 'special.move':
      if (arg) moveToSpecial(arg);
      break;
    case 'window.pin.toggle':
      togglePinned();
      break;
    case 'window.focus_parent':
      focusParent();
      break;
    /* Lock the container the focused window is in against new arrivals, or
       unlock it. Hyprland's `deny_from_group`, and the half of it that can be
       a chord — the rule matcher is the other. Nothing happens on a plain
       split, which has no tabs to protect. */
    case 'group.lock': {
      if (focusedId == null) break;
      const parent = findLeaf(focusedId)?.parent;
      if (isGroup(parent)) {
        parent.locked = !parent.locked;
        relayoutAll();
      }
      break;
    }
    case 'rule.toggle': {
      const name = arg;
      if (!name) break;
      if (disabledRuleNames.has(name)) {
        disabledRuleNames.delete(name);
      } else {
        disabledRuleNames.add(name);
      }
      reapplyWindowRules();
      break;
    }
    case 'rule.enable': {
      const name = arg;
      if (!name) break;
      disabledRuleNames.delete(name);
      reapplyWindowRules();
      break;
    }
    case 'rule.disable': {
      const name = arg;
      if (!name) break;
      disabledRuleNames.add(name);
      reapplyWindowRules();
      break;
    }
    case 'window.move': {
      if (focusedId == null && selectedIds.size === 0) break;

      /* On the canvas a window is moved across the plane rather than through a
         tree, and running off the edge of the screen is not running out of
         workspace — the plane has no edge, and the view follows. Falling
         through to moveViewToOutput would carry the window to the other
         monitor the first time it reached the edge of this one, which is a
         plane that is not infinite after all. */
      if (layoutModeOf() === 'canvas') {
        if (focusedId != null) canvasMoveFocused(arg);
        break;
      }

      if (layoutModeOf() === 'scrolling') {
        if (selectedIds.size > 0) {
          if (!scrollMoveSelected(arg) && focusedId != null) {
            moveViewToOutput(focusedId, arg);
          }
        } else if (focusedId != null) {
          if (!scrollMove(arg, focusedId)) {
            moveViewToOutput(focusedId, arg);
          }
        }
        break;
      }

      if (selectedContainer != null && selectedContainer !== workspaces.get(activeWorkspace())) {
        if (!moveContainer(selectedContainer, arg) && focusedId != null) {
          moveViewToOutput(focusedId, arg);
        }
      } else if (focusedId != null) {
        if (isFloating(focusedId)) {
          const step = 40;
          moveByDelta(focusedId,
            arg === 'left' ? -step : arg === 'right' ? step : 0,
            arg === 'up' ? -step : arg === 'down' ? step : 0);
        } else if (!moveLeaf(focusedId, arg)) {
          moveViewToOutput(focusedId, arg);
        } else {
          relayoutAll();
        }
      }
      break;
    }
    case 'layout.split':
      pendingSplit = arg === 'vertical' ? 'vertical' : 'horizontal';
      break;
    /* Switch arrangement without editing the config file. No argument cycles,
       which is what a single key wants to do; a name picks one outright. */
    case 'layout.mode': {
      const workspace = activeWorkspace();
      const current = tilingModeOf(workspace);
      const next = TILING_MODES.includes(arg)
        ? arg
        : TILING_MODES[(TILING_MODES.indexOf(current) + 1) % TILING_MODES.length];
      if (next !== current) {
        setWorkspaceRuntime(workspace, 'tiling_mode', next);
        /* Nothing to invalidate: the next relayout works out what the shape
           should be and compares it against what is there. */
        relayoutAll();
      }
      break;
    }
    /* Switch layout model without editing the config file. No argument cycles,
       which is what a single key wants to do; a name picks one outright. The
       tree survives the switch — every model reads the same one — so this is a
       change of presentation and not of what is open. */
    case 'layout.model': {
      const workspace = activeWorkspace();
      const current = layoutModeOf(workspace);
      const next = LAYOUT_MODES.includes(arg)
        ? arg
        : LAYOUT_MODES[(LAYOUT_MODES.indexOf(current) + 1) % LAYOUT_MODES.length];
      if (next !== current) {
        setWorkspaceRuntime(workspace, 'layout', next);
        clearSelection();
        normaliseForLayout(workspace);
        relayoutAll();
      }
      break;
    }
    case 'clipboard':
      toggleClipboard();
      break;
    /* The launcher. Bound to Mod4+d by default — the shell verb rather than
       an exec, for the reason the clipboard picker is one: the compositor
       keeps the list and the page draws it. */
    case 'launcher':
      toggleLauncher();
      break;
    /* The notification centre — what was notified while nobody was looking.
       A shell verb rather than a compositor action for the same reason the
       clipboard picker is one: the compositor keeps the list, the page draws
       it. */
    case 'notifications':
      toggleNotificationCentre();
      break;
    case 'notifications.dnd':
      setNotificationDnd(arg === 'on' ? true
        : arg === 'off' ? false : !notificationDndManual);
      break;
    /* The two radios. Bound to Mod4+Shift+n and Mod4+Shift+t, and reachable
       by clicking the bar's network module — the same two ways in the
       clipboard and the power picker have between them. */
    case 'network':
      toggleNetworkPicker();
      break;
    case 'bluetooth':
      toggleBluetoothPicker();
      break;
    /* The power picker: the profiles the daemon offers, then the rows that
       are always there — suspend, power off, reboot, quit. A shell verb for
       the same reason the clipboard and the network radios are: the
       compositor keeps the list and the page draws it. */
    case 'power':
      togglePowerPicker();
      break;
    /* The calendar under the clock. A shell verb as well as a click on the
       module, which is the pair the network picker and the power picker each
       have: the pointer is the obvious way in, and a desk driven from the
       keyboard should not have to reach for one to see what the date is. */
    case 'calendar':
      toggleCalendar();
      break;
    /* The on-screen keyboard. Bound to Mod4+Shift+k for a desk that has a
       real keyboard and wants to raise it anyway; a touch-only desk never
       needs the chord, because `osk.wanted` already brings it up. See
       osk.js. */
    case 'settings':
      toggleSettings();
      break;
    case 'osk':
      toggleOsk();
      break;

    case 'bar.toggle':
      toggleBar();
      break;
    case 'layout.toggle':
      toggleLayout();
      break;
    case 'layout.resize':
      resizeFocused(arg);
      break;
    case 'window.fullscreen.set': {
      /* A client asked to go fullscreen itself, e.g. a video player. */
      const id = Number(args[0]);
      const on = args[1] === '1';
      if (Number.isFinite(id) && views.has(id)) {
        if (isFullscreen(id) === on) break;
        /* The client asked for this itself, so it already knows — just lay it
         * out, without echoing the state back and starting a loop. */
        const workspace = workspaceOf(id);
        if (on) {
          const previous = workspace !== null ? (fullscreens.get(workspace) ?? null) : null;
          if (workspace !== null) fullscreens.set(workspace, id);
          if (previous !== null && previous !== id) {
            send({ type: 'view.fullscreen', id: previous, fullscreen: false });
          }
          /* The window may still be mid-flip — a moment-old window sliding to
           * its place. Its transform would keep the pump feeding the client a
           * moving rectangle while the fullscreen handshake is in progress,
           * which wine reads as the request being refused. Clear the transform
           * now without reporting the pre-fullscreen rectangle; relayoutAll()
           * applies `.fullscreen` and `.has-fullscreen`, and reportGeometry()
           * right after sends the settled output rectangle immediately. */
          cancelFlip(id, false);
        } else {
          /* By id rather than by the workspace asked for here: a player that
           * exits fullscreen after moving is recorded against the workspace it
           * went fullscreen on, and looking only where it is now leaves the
           * claim behind on the screen that has to stop honouring it. What the
           * cover does to the popups is the layout pass's to answer, below. */
          forgetFullscreen(id);
        }
        relayoutAll();
        if (on) reportGeometry(id);
      }
      break;
    }
    case 'window.maximized.set': {
      const id = Number(args[0]);
      if (Number.isFinite(id)) setMaximized(id, args[1] === '1', false);
      break;
    }
    case 'window.minimized.set': {
      const id = Number(args[0]);
      if (Number.isFinite(id)) setMinimized(id, args[1] === '1', false);
      break;
    }
    case 'layout.resize.delta': {
      const dx = Number(args[0]);
      const dy = Number(args[1]);
      const amount = Number(args[2]);
      if (Number.isFinite(dx) && Number.isFinite(dy) && Number.isFinite(amount)) {
        resizeByDelta(dx, dy, amount, args[3]);
      }
      break;
    }
    case 'layout.move.delta': {
      const dx = Number(args[0]);
      const dy = Number(args[1]);
      const amount = Number(args[2]);
      if (Number.isFinite(dx) && Number.isFinite(dy) && Number.isFinite(amount)) {
        moveByDelta(dx, dy, amount);
      }
      break;
    }
    /* Mod4 + left drag on the desktop, where there is no window to take hold
       of. Only the canvas has a view to move, so it is a no-op everywhere else
       — the compositor cannot tell which layout is running and should not have
       to guess. */
    case 'canvas.pan.delta': {
      const dx = Number(args[0]);
      const dy = Number(args[1]);
      if (Number.isFinite(dx) && Number.isFinite(dy)) canvasPanBy(dx, dy);
      break;
    }
    /* The button that was driving any of the three above came up. Nothing
       moves; what ends is the gesture, and with it the coalescing and the
       suppressed animations. */
    case 'layout.drag.end':
      /* Before the layout is settled: a window dropped on a group joins it
         instead of staying where the hand left it. Hyprland's
         `group:drag_into_group`; a no-op when nothing was dragged. */
      finishWindowDrag();
      endGesture();
      break;
    case 'layout.float.toggle':
      toggleFloating(focusedId);
      break;
    case 'layout.tabbed':
      setContainerLayout('tabbed');
      break;
    case 'layout.stacked':
      setContainerLayout('stacked');
      break;

    /* Scrolling layout, and the canvas for `next`/`prev`. Bound only when the
       compositor is configured for one of them, but harmless to receive
       otherwise.

       Two layouts answer this because two layouts have windows the compositor
       cannot see: a column scrolled off the strip and a window panned off the
       plane are both reported as not on screen, and the compositor's own
       cycle walks what is on screen. Everywhere else Mod4+Tab stays where it
       has always been. */
    case 'layout.focus':
      clearSelection();
      if (layoutModeOf() === 'canvas') {
        canvasFocusStep(arg !== 'prev');
      } else {
        scrollFocus(arg);
      }
      break;
    case 'layout.consume':
      consumeWindow();
      break;
    case 'layout.expel':
      expelWindow();
      break;
    case 'layout.column.width':
      cycleColumnWidth();
      break;
    case 'layout.column.height':
      cycleWindowHeight();
      break;

    /* Touchpad. The compositor keeps three-finger swipes for itself and sends
       them here; everything else goes to the focused client. */
    case 'gesture.scroll':
      if (Number.isFinite(Number(arg))) gestureScroll(Number(arg));
      break;
    case 'gesture.settle':
      gestureSettle();
      endGesture();
      break;
    case 'layout.overview':
      setOverview(!overviewActive);
      break;

    /* Solar. Bound only when the compositor is configured for it, and each of
       these is a no-op in the other two layouts rather than an error: a chord
       left over in someone's config file should do nothing, not log. */
    case 'solar.ray':
      if (layoutModeOf() === 'solar') {
        clearSelection();
        solarRay(arg);
      }
      break;
    case 'solar.spin':
      if (layoutModeOf() === 'solar') solarSpin(Number(arg) < 0 ? -1 : 1);
      break;
    case 'solar.slingshot':
      if (layoutModeOf() === 'solar') solarSlingshot();
      break;
    case 'solar.mass':
      if (layoutModeOf() === 'solar') solarMass(Number(arg) < 0 ? -1 : 1);
      break;
    case 'solar.field':
      if (layoutModeOf() === 'solar') solarToggleField();
      break;

    /* Canvas. Bound only when the compositor is configured for it, and each of
       these is a no-op in the other layouts rather than an error — the same
       bargain solar's chords make. canvasTarget() is where that no-op lives,
       so nothing here has to ask twice. */
    case 'canvas.pan':
      canvasPanDirection(arg);
      break;
    case 'canvas.zoom':
      canvasZoom(arg);
      break;
    case 'canvas.fit':
      canvasFit();
      break;
    case 'canvas.home':
      canvasHome();
      break;
    case 'canvas.fill':
      canvasFillFocused();
      break;
    case 'output.hdr':
      /* No state of its own: the compositor owns whether an output is in HDR,
         and toggling is asking it to flip whatever it currently has. */
      send({ type: 'output.hdr', name: activeOutputName() });
      break;
    case 'workspace.step':
      clearSelection();
      if (Number.isFinite(Number(arg))) stepWorkspaceOnActive(Number(arg));
      break;
    case 'mode.changed':
      currentMode = arg || 'default';
      renderBars();
      break;
    case 'output.focus':
      focusOutputDirection(arg);
      break;
    default:
      console.warn('unknown shell command:', command, args);
  }
}

/* Live gesture ownership was declared before begin and stays on this record
 * until end, even if focus, output or layout changes under the fingers. */
function handleLiveGesture(message) {
  if (message.type === 'gesture.begin') {
    /* A backend interruption can lose an end event. Restore the old sequence
     * before accepting the next begin rather than applying new deltas to its
     * frozen workspace. */
    if (liveGesture !== null) cancelLiveGesture();
    if (message.kind === 'swipe' && message.fingers === 3) {
      const output = outputs.get(activeOutputName());
      if (!output || layoutModeOf(output.workspace) !== 'scrolling') return;
      liveGesture = {
        kind: 'swipe', workspace: output.workspace,
        start: scrollOffsets.get(output.workspace) ?? 0,
      };
      gestureWorkspace = output.workspace;
      gestureRelayout();
    } else if (message.kind === 'pinch' && message.fingers === 2) {
      const pinch = canvasPinchBegin();
      if (pinch) {
        liveGesture = { kind: 'pinch', pinch };
        gestureRelayout();
      }
    }
    return;
  }

  if (liveGesture === null || message.kind !== liveGesture.kind) return;
  if (message.type === 'gesture.update') {
    if (liveGesture.kind === 'swipe') {
      const dx = Number(message.dx);
      if (Number.isFinite(dx)) {
        gestureScroll(-dx, liveGesture.workspace, liveGesture.start);
      }
    } else {
      canvasPinchUpdate(liveGesture.pinch, Number(message.scale));
    }
    return;
  }

  if (message.type !== 'gesture.end') return;
  const gesture = liveGesture;
  liveGesture = null;
  if (gesture.kind === 'swipe') {
    if (message.cancelled) {
      scrollOffsets.set(gesture.workspace, gesture.start);
      gestureWorkspace = null;
      endGesture(true);
    } else {
      gestureSettle();
      endGesture();
    }
  } else {
    if (message.cancelled) canvasPinchCancel(gesture.pinch);
    endGesture(message.cancelled);
  }
}

function cancelLiveGesture() {
  const gesture = liveGesture;
  liveGesture = null;
  if (!gesture) return;
  if (gesture.kind === 'swipe') {
    scrollOffsets.set(gesture.workspace, gesture.start);
    gestureWorkspace = null;
  } else {
    canvasPinchCancel(gesture.pinch);
  }
  endGesture(true);
}

/* ------------------------------------------------------------------------
 * Inbound
 * --------------------------------------------------------------------- */

let initialConfigReady = false;
/* Whether this page has been given the session to restore. Until it has, a
   Config message is the page's only source of layout policy and may still
   reset a runtime command made since it started. Once `session.restore` has
   arrived — it precedes the initial Config on the wire — a later Config must
   not drop what the restore put in place or the runtime choices made after
   it: the compositor re-announces the whole Config for a runtime setter and
   for the `view.query` that follows an output.layout. See the config case. */
let sessionRestored = false;
let layoutLoadGeneration = 0;
let widgetLoadGeneration = 0;
let wallpaperLoadGeneration = 0;
let notificationLoadGeneration = 0;
const pendingViewReplay = [];

const EXTENSION_SPECS = {
  layout: {
    kind: 'layout',
    registry: layoutRegistry,
    sources: layoutSources,
    getGeneration: () => layoutLoadGeneration,
    bumpGeneration: () => ++layoutLoadGeneration,
  },
  widget: {
    kind: 'widget',
    registry: widgetRegistry,
    sources: widgetSources,
    getGeneration: () => widgetLoadGeneration,
    bumpGeneration: () => ++widgetLoadGeneration,
  },
  wallpaper: {
    kind: 'wallpaper',
    registry: wallpaperRegistry,
    sources: wallpaperSources,
    getGeneration: () => wallpaperLoadGeneration,
    bumpGeneration: () => ++wallpaperLoadGeneration,
  },
  notification: {
    kind: 'notification',
    registry: notificationRegistry,
    sources: notificationSources,
    getGeneration: () => notificationLoadGeneration,
    bumpGeneration: () => ++notificationLoadGeneration,
  },
};

/* Whether a URL may be loaded as a shell extension script. This mirrors
 * `is_local_shell_url` / the bridge's `bridgeOriginAllowed` on the Rust side:
 * `file:` with an empty or loopback authority, plus loopback `http(s):`.
 * The compositor already resolves extensions to local `file://` URLs, but
 * the shell is the last boundary before script execution in a page that owns
 * `session.unlock` passwords and `shell.exec` — a compromised or
 * misconfigured IPC peer must not get arbitrary script execution here.
 * `VIEWPORT_ALLOW_REMOTE_SHELL=1` is honored only through the bridge's own
 * `ALLOW_REMOTE` flag (injected by the compositor; `window.ALLOW_REMOTE` /
 * `globalThis.ALLOW_REMOTE` when present), never inferred from the page's
 * own origin. */
function extensionScriptUrlAllowed(rawUrl) {
  let url;
  try {
    const base = typeof location !== 'undefined' && location.href
      ? location.href : 'file:///';
    url = new URL(rawUrl, base);
  } catch {
    return false;
  }
  const protocol = url.protocol.toLowerCase();
  const host = (url.hostname || '').toLowerCase();
  const isLoopbackHost = host === '' || host === 'localhost'
    || host === '127.0.0.1' || host === '::1' || host === '[::1]';
  if (protocol === 'file:') {
    if (!isLoopbackHost) return false;
    if (url.username || url.password) return false;
    return true;
  }
  if (protocol !== 'http:' && protocol !== 'https:') return false;
  if (url.username || url.password) return false;
  if (host === 'localhost' || host === '127.0.0.1'
      || host === '::1' || host === '[::1]') {
    return true;
  }
  const allowRemote = typeof ALLOW_REMOTE !== 'undefined' ? ALLOW_REMOTE
    : (typeof window !== 'undefined' ? window.ALLOW_REMOTE
      : (typeof globalThis !== 'undefined' ? globalThis.ALLOW_REMOTE : undefined));
  return allowRemote === true;
}

function loadExtensionScript(spec, entry, generation) {
  const { kind, registry, sources, getGeneration } = spec;
  return new Promise((resolve, reject) => {
    if (!entry || typeof entry.name !== 'string' || typeof entry.url !== 'string') {
      reject(new Error(`invalid ${kind} extension manifest entry`));
      return;
    }
    if (!extensionScriptUrlAllowed(entry.url)) {
      reject(new Error(`${kind} extension script URL is not local: ${entry.url}`));
      return;
    }
    if (sources.get(entry.name) === entry.url) {
      resolve();
      return;
    }
    if (registry.has(entry.name)) {
      reject(new Error(`${kind} ${entry.name} was already registered by another script`));
      return;
    }
    const script = document.createElement('script');
    script.src = entry.url;
    script.async = false;
    script.dataset[`${kind}Name`] = entry.name;
    script.dataset[`${kind}Generation`] = String(generation);
    script.onload = () => {
      if (generation !== getGeneration()) {
        reject(new Error(`stale load of ${entry.url}`));
        return;
      }
      if (!registry.has(entry.name)) {
        reject(new Error(`${entry.url} did not register ${kind} ${entry.name}`));
        return;
      }
      sources.set(entry.name, entry.url);
      resolve();
    };
    script.onerror = () => reject(new Error(`could not load ${entry.url}`));
    document.head.append(script);
  });
}

function loadExtensionManifest(spec, entries, generation) {
  const manifest = Array.isArray(entries) ? entries : [];
  const pending = manifest.filter((entry) => {
    if (spec.sources.get(entry?.name) === entry?.url) return false;
    /* An extension already registered directly in-page without a script URL
       (custom shell markup or test harnesses) needs no fetch; one registered
       by a different script URL still runs through loadExtensionScript so the
       duplicate-source conflict is logged and rejected. */
    if (!spec.sources.has(entry?.name) && spec.registry.has(entry?.name)) {
      return false;
    }
    return true;
  });
  if (pending.length === 0) return null;
  return (async () => {
    let ok = true;
    for (const entry of pending) {
      try {
        await loadExtensionScript(spec, entry, generation);
      } catch (error) {
        ok = false;
        console.error(`${spec.kind} extension: ${error.message}`);
      }
    }
    return ok;
  })();
}

/* Bump the load generation for `spec`, fetch any pending manifest scripts,
 * and run `applyFn(ok)` once ready (synchronously when nothing needs to be
 * fetched, or after the manifest resolves if still the latest generation).
 * When `applyNow` is true (widgets), `applyFn(true)` also runs immediately so
 * built-in items render while custom scripts are in flight. */
function runExtensionConfig(spec, entries, applyFn, errorContext, { applyNow = false } = {}) {
  const generation = spec.bumpGeneration();
  const loading = loadExtensionManifest(spec, entries, generation);
  const run = (ok) => {
    if (generation !== spec.getGeneration()) return;
    /* Contained: async completions run after the config case has moved on, and
       a throw here would otherwise be an unhandled rejection nobody sees. */
    try {
      applyFn(ok);
    } catch (error) {
      console.error(`viewport: ${errorContext}: ${error?.message ?? error}`);
    }
  };
  if (applyNow) {
    applyFn(true);
    if (loading) loading.then(run);
    return;
  }
  if (loading) {
    loading.then(run);
  } else {
    run(true);
  }
}

function loadLayoutScript(entry, generation) {
  return loadExtensionScript(EXTENSION_SPECS.layout, entry, generation);
}

function loadLayoutExtensions(entries, generation) {
  return loadExtensionManifest(EXTENSION_SPECS.layout, entries, generation);
}

function loadWidgetScript(entry, generation) {
  return loadExtensionScript(EXTENSION_SPECS.widget, entry, generation);
}

function loadWidgetExtensions(entries, generation) {
  return loadExtensionManifest(EXTENSION_SPECS.widget, entries, generation);
}

function loadWallpaperScript(entry, generation) {
  return loadExtensionScript(EXTENSION_SPECS.wallpaper, entry, generation);
}

function loadWallpaperExtensions(entries, generation) {
  return loadExtensionManifest(EXTENSION_SPECS.wallpaper, entries, generation);
}

function loadNotificationScript(entry, generation) {
  return loadExtensionScript(EXTENSION_SPECS.notification, entry, generation);
}

function loadNotificationExtensions(entries, generation) {
  return loadExtensionManifest(EXTENSION_SPECS.notification, entries, generation);
}

/* Which notification extension is selected, or null for the shell's own
 * popups. Unlike a wallpaper there is nothing to apply now: the descriptor's
 * filter/render are called per notification as it arrives. */
let activeNotificationExtension = null;
function applyNotificationExtension(name) {
  const wanted = typeof name === 'string' && name.trim() !== '' ? name.trim() : null;
  if (wanted !== null && !notificationRegistry.has(wanted)) {
    console.error(`notification extension: ${wanted} is not registered`);
  }
  activeNotificationExtension = wanted;
}

/* The selected notification descriptor, or null. Read per notification. */
function activeNotificationDescriptor() {
  return activeNotificationExtension === null
    ? null : notificationRegistry.get(activeNotificationExtension) ?? null;
}

/* Game mode: strip shell animations, hide the bar and pause the wallpaper
 * drift while gaming, cutting compositing overhead and distraction. One toggle,
 * restored on the way out. The shell does the work; the compositor carries the
 * flag (config.game_mode) and the keybinding. The motion pace is applied by the
 * config handler (which owns applyMotion); this owns the class, the wallpaper
 * pause/resume and the bar relayout. */
let gameMode = false;
let lastMotionConfig = null;

/* Whether the built-in lock screen draws as a translucent scrim over the
 * wallpaper (config.lock_transparent). lock.js reads it when the lock goes up;
 * the desktop furniture is hidden while locked so only the wallpaper shows
 * through. Off is the opaque, fail-closed cover. */
let lockTransparent = false;

function applyGameMode(on) {
  on = on === true;
  if (gameMode === on) return;
  gameMode = on;
  document.documentElement.classList.toggle('game-mode', on);
  /* Tell the active wallpaper extensions to pause or resume their drift. The
     game-mode class also pauses CSS animations as a fallback for extensions
     that declare no hook (and for ones re-applied while game mode is on). */
  for (const output of outputs.values()) {
    const name = activeWallpaperExtensions.get(output.name);
    if (name === undefined) continue;
    const desc = wallpaperRegistry.get(name);
    const hook = on ? desc?.pause : desc?.resume;
    if (typeof hook === 'function') {
      try {
        hook.call(desc, { root: output.el });
      } catch (error) {
        console.error(`wallpaper extension ${name}: ${error?.message ?? error}`);
      }
    }
  }
  /* The bar hides/shows through the relayout, which reads gameMode. */
  if (typeof relayoutAll === 'function') relayoutAll();
}

function finishLayoutConfig(message) {
  /* The gate at the bottom lives in a `finally`, deliberately: it must open
     even when the pass above throws. A layout extension's render, a rule's
     re-apply — anything that runs here is one more piece of code a throw can
     come out of, and a gate left shut is worse than any of them failing: every
     later view message queues in pendingViewReplay forever and the desktop
     never draws a window. */
  try {
    const declared = new Set((message.layout_extensions ?? []).map((entry) => entry.name));
    const availableModes = [
      ...BUILTIN_LAYOUT_MODES,
      ...[...declared].filter((name) => layoutRegistry.has(name)),
    ];
    LAYOUT_MODES.splice(0, LAYOUT_MODES.length, ...availableModes);
    const available = BUILTIN_LAYOUT_MODES.includes(message.layout) || declared.has(message.layout);
    const next = available && layoutRegistry.has(message.layout)
      ? message.layout : 'tiling';
    if (next !== layoutMode) {
      layoutMode = next;
      normaliseForLayout();
    }
    reapplyWindowRules();
    relayoutAll();
    settingsChanged();
  } finally {
    if (!initialConfigReady) {
      initialConfigReady = true;
      /* view.query sends Config and then mapped windows in one reply. Async script
         loads hold those following view.added events here until registration has
         completed, without adding a second config request to the protocol. */
      for (const pending of pendingViewReplay.splice(0)) {
        /* Each one runs the whole dispatch, which contains its own throws —
           but this loop is the last thing between the desktop and a wedged
           replay, so a dispatch that somehow throws anyway costs one queued
           message and not the rest of them. */
        try {
          window.dispatchEvent(new CustomEvent('viewport', { detail: pending }));
        } catch (error) {
          console.error(`viewport: replay: ${error?.message ?? error}`);
        }
      }
    }
  }
}

function applyConfigMessage(message) {
  /* The whole message, kept as it arrived, for the settings panel to draw
     its switches from. Before anything below unpacks it: what the panel
     needs is what the compositor *said*, not what the page did with it. */
  shellConfig = message;
  /* Config is the base layer, but it is only a reset until the session has
     been restored. `session.restore` (which restores the persisted
     per-workspace layout choices) arrives before the initial Config on a
     real load, and a Config also arrives for every runtime setter and for
     the `view.query` that follows an output.layout. Clearing after a
     restore dropped both those choices and the ones made this session;
     before any restore there is nothing to lose, which is the one case a
     plain config message may still reset a runtime command. */
  if (!sessionRestored) workspaceRuntime.clear();
  /* Which layout model to run. Sent on connect and on reload, so switching
     it in the config file and reloading takes effect without a restart —
     the tree survives, it is only presented differently. */
  windowRules = Array.isArray(message.rules) ? message.rules : [];
  applyTheme(message.theme);
  applyGaps(message.gaps);
  /* Game mode first, so the motion pace below already knows whether the
     desk is gaming. The configured pace is kept so toggling game mode off
     restores it rather than the stylesheet default. */
  lastMotionConfig = message.motion;
  applyGameMode(message.game_mode);
  lockTransparent = message.lock_transparent === true;
  /* How the desktop moves: the pace and the curve, landed on `--anim`,
     `--anim-slow` and `--ease`, plus the switch the system's
     reduced-motion setting also throws. Absent leaves the stylesheet.
     Game mode zeroes the pace whatever the config says. */
  applyMotion(gameMode ? { enabled: false } : message.motion);
  /* Whether a new window joins the tabbed container it was opened from.
     Absent leaves the shell's own axis rule. */
  applyGroup(message.group);
  applyWorkspaceRules(message.workspaces);
  applyBorder(message.border);
  /* Whether the floating bar is glass or flat, before the mode that decides
     whether there is a floating bar to apply it to. Absent is glass, which
     is what a config file that says nothing has always got. */
  applyBarBlur(message.bar_blur);
  applyBarMode(message.bar);
  /* Widget, wallpaper and notification extensions share the same generation-
     guarded manifest loader. Widgets also render built-ins immediately while
     any custom scripts are still in flight. */
  runExtensionConfig(
    EXTENSION_SPECS.widget,
    message.widget_extensions,
    () => {
      applyBarWidgets(message.bar_widgets);
      applyBarItems(message.bar_items);
    },
    'bar widgets',
    { applyNow: true },
  );
  /* The OLED drive-budget guard mode, read before the extension is applied
     so the first sample already honours it. */
  applyWallpaperOledGuard(message.wallpaper_oled_guard);
  runExtensionConfig(
    EXTENSION_SPECS.wallpaper,
    message.wallpaper_extensions,
    () => refreshWallpaperExtensions(message),
    'wallpaper',
  );
  runExtensionConfig(
    EXTENSION_SPECS.notification,
    message.notification_extensions,
    () => applyNotificationExtension(message.notification_extension),
    'notification',
  );
  /* How the clock is written, and with it the calendar under it: the
     locale, the twelve-or-twenty-four-hour choice and an optional format
     string. Absent is not en-US and not any other tag written down here —
     it is the locale the engine is running under, which is what the
     session already said with LANG. */
  applyClock(message.clock);
  /* 'auto', 'manual' or 'off' — see applyOskMode in osk.js for what
     changing it does to a keyboard already on screen. */
  applyOskMode(message.osk);
  /* Absent means on: a config file that says nothing should get the
     explanation, and only someone who has read it once turns it off. */
  document.documentElement.classList.toggle('no-logo',
    message.logo === false);
  document.documentElement.classList.toggle('no-tutorial',
    message.tutorial === false);
  /* The keymap as the compositor will really act on it, for the tutorial
     on an empty desktop. Absent from an older compositor, which leaves the
     two lines the markup ships with rather than emptying the box. */
  if (Array.isArray(message.binds)) {
    keybinds = message.binds.filter(
      (bind) => bind && typeof bind.chord === 'string'
        && typeof bind.action === 'string');
    renderKeybinds();
  }
  /* Something is being drawn behind the page — a terminal, as the
     wallpaper — so the gradient in `body` has to go, or it is painted over
     the thing it is meant to reveal. Absent means nothing is back there,
     which is every desktop that has not asked for one. */
  document.documentElement.classList.toggle('behind',
    message.background_terminal === true);
  applyWallpaperConfig(message);
  /* Absent means on, matching the compositor's own default: only an
     explicit false keeps focus on the monitor it is on. */
  focusCrossesOutputs = message.focus_crosses_outputs !== false;
  /* Absent is manual: the tree of splits this has always built. A mode
     arriving while windows are open rearranges them on the next relayout,
     so switching it in the config file and reloading is enough. */
  {
    const next = TILING_MODES.includes(message.tiling_mode)
      ? message.tiling_mode : 'manual';
    if (next !== tilingMode) {
      tilingMode = next;
    }
  }
  /* Load every explicitly declared extension before selecting one. The
   * initial session/view replay is gated in finishLayoutConfig above.
   *
   * The layout pass runs whatever changed: everything above is either a style
   * the browser reflows for or a value the geometry pass reads — the gaps, the
   * border's width, whether a lone window is drawn square — and the compositor
   * is told about all of it through `view.layout`, which is only sent when a
   * measurement differs from the last one that was sent. */
  runExtensionConfig(
    EXTENSION_SPECS.layout,
    message.layout_extensions,
    () => finishLayoutConfig(message),
    'config',
    { applyNow: initialConfigReady },
  );
}

/* Every inbound message, dispatched on its own type.
 *
 * Called from the single 'viewport' listener below under a try/catch, so this
 * whole switch may assume its throw is contained and logged — a throw in any
 * one case costs that message and nothing else. The listener is what keeps a
 * throw from skipping finishLayoutConfig or the replay gate; see it. */
function dispatchViewport(message) {
  switch (message.type) {
    case 'config':
      applyConfigMessage(message);
      break;

    case 'modifiers':
      /* Only sent while the bar is on 'auto'. */
      if (logoHeld !== !!message.logo) {
        logoHeld = !!message.logo;
        relayoutAll();
      }
      break;

    case 'output.layout':
      syncOutputs(message.outputs);
      /* A lock screen is built from the outputs that exist when it goes up,
         and nothing re-sends the lock when one comes or goes: Rust
         re-announces it only from a session query, while a monitor unplugged,
         a mode applied or a layer surface arriving announces this and nothing
         else. Without the redraw the password box can be stranded on a screen
         nobody can see. It is keyed, so a layout that changed nothing leaves
         the caret where it is. */
      refreshLockScreenForLayout();
      if (initialConfigReady) send({ type: 'view.query' });
      /* The panel's Displays section is drawn from these, so a monitor
         unplugged — or a mode that has just been applied — redraws it. */
      settingsChanged();
      break;

    /* The runtime settings were written down. Only the panel cares, and only
       so it can say so on the line along its bottom. */
    case 'config.saved':
      settingsWasSaved(message.path);
      break;

    case 'view.added':
      addView(message);
      break;

    /* A client outside the shell — an external bar, over `ext-workspace-v1` —
       asked for something to happen to a workspace. Nothing has happened in
       the compositor yet; see workspaceRequested(). */
    case 'workspace.request':
      workspaceRequested(message);
      break;

    case 'view.props': {
      const view = views.get(message.id);
      if (view) {
        view.title = message.title;
        view.app_id = message.app_id;
        if (message.tag !== undefined) view.tag = message.tag;
        /* `wp_content_type_v1` can change while a window is open — a video
           starts playing — and a rule that matches it is resolved again. */
        if (typeof message.content === 'string') view.content = message.content;
        syncWindowTitle(view);
        reapplyWindowRule(message.id);
        renderBars();
        notifyShellExtensionsState();
      }
      break;
    }

    /* Whose dialog this is, said after the fact. A dialog an application opens
       itself arrives with its parent on `view.added`; one that comes from the
       portal — a file chooser, in another process — is parented over
       xdg-foreign well after it has mapped, and until this message the shell
       has a window belonging to nothing. */
    case 'view.parent': {
      const view = views.get(message.id);
      if (view) {
        view.parent = Number.isFinite(message.parent) ? message.parent : null;
        /* The canvas placed it in the middle of the view for want of anything
           better; now there is something better. A no-op in every other
           layout, and for a window someone has since moved themselves. */
        if (canvasReparented(message.id)) relayoutAll();
      }
      break;
    }

    /* The client was configured at a different size from the one asked for,
       because it would not go as small as the layout wanted. The canvas holds
       a rectangle that *is* the client's size, so it has to take the correction
       — otherwise everything measured against that rectangle, a dialog centred
       on it most visibly, is out by the difference. */
    case 'view.configured': {
      const configuredWidth = Number(message.width);
      const configuredHeight = Number(message.height);
      const canvasChanged = canvasConfigured(message.id, configuredWidth, configuredHeight);
      const viewChanged = typeof handleViewConfigured === 'function'
        && handleViewConfigured(message.id, configuredWidth, configuredHeight);
      if (canvasChanged || viewChanged) relayoutAll();
      break;
    }

    case 'view.removed':
      selectedIds.delete(message.id);
      removeView(message.id);
      /* A window that goes — force-quit or on its own — takes its
         not-responding dialog with it. */
      hideAnrDialog(message.id);
      break;

    case 'view.focused': {
      const nextId = message.id || null;
      if (nextId != null && !selectedIds.has(nextId)) {
        clearSelection();
      }
      /* A click on a window is given to the client, so the document listener
         at the bottom of this file never sees it. The focus moving is what
         that click looks like from here, and an open menu has to go with it. */
      closeTrayMenu();
      focusedId = nextId;
      /* The whole state transition for the matrix layout: one splice, and the
         relayout at the bottom of this case reads the array as it now stands.
         Kept here rather than inside that layout's own plan because the
         history is what was focused *in what order*, which a plan built from
         the current focus alone cannot recover. */
      matrixFocused(focusedId);
      /* And the canvas pans to whatever was just focused, if it is not already
         on screen. Here rather than in its own plan for the same reason: the
         plan is a function of where the view is, and this is what moves it. */
      canvasFocused(focusedId);
      const found = focusedId != null ? findLeaf(focusedId) : null;
      if (found) {
        /* Focusing a window on a hidden workspace brings that workspace to a
         * monitor rather than leaving the user looking at nothing. */
        let host = hostOfWorkspace(found.workspace);
        if (host === null) {
          host = activeOutputName();
          const output = outputs.get(host);
          if (output) output.workspace = found.workspace;
        }
        setActiveOutput(host);
      }
      relayoutAll();
      break;
    }

    case 'status.update':
      /* Nothing in a status sample can change the workspace set, the window
         list or the focus, so the chrome is left exactly as it is. */
      lastStatus = message;
      renderBarsModules();
      if (message.osd) showStatusOsd(message);
      notifyShellExtensionsState();
      break;

    case 'ai.usage':
      aiUsage = new Map((message.usage || []).map((usage) =>
        [usage.provider, usage]));
      renderBarsWidgets();
      break;

    case 'ai.auth':
      aiAuth.set(message.provider, message);
      if (message.state === 'pending' && message.url) {
        send({ type: 'shell.exec', command: `xdg-open ${shQuote(message.url)}` });
      }
      renderBarsWidgets();
      break;

    case 'screencast.pick':
      /* Sent whole every time the highlight moves: the compositor owns the
         selection because it owns the keyboard. */
      showScreencastPicker(message);
      break;

    case 'screencast.pick.done':
      hideScreencastPicker(message.id);
      break;

    case 'view.anr':
      showAnrDialog(message);
      break;

    case 'view.anr_resolved':
      hideAnrDialog(message.id);
      break;

    case 'screencast.active':
      setScreencastActive(message.active === true);
      break;

    case 'shortcuts.pick':
      /* Sent once rather than per keypress: there is no highlight to move,
         because the answer is yes or no to the whole list. */
      showShortcutsPicker(message);
      break;

    case 'shortcuts.pick.done':
      hideShortcutsPicker(message.id);
      break;

    case 'clipboard.history':
      /* Sent on every copy and in answer to clipboard.query. Drawn only while
         the picker is open; see applyClipboard. */
      applyClipboard(message.entries ?? []);
      break;

    case 'launcher.list':
      /* Sent in answer to launcher.query — on open and on every keystroke of
         the filter. The generation is the list's, and a launch carries it
         back. Drawn only while the picker is open; see applyLauncher. */
      applyLauncher(message.apps ?? [], message.generation);
      break;

    case 'notification.history':
      /* Sent whenever the compositor's record changes and in answer to
         notification.list. Drawn only while the centre is open; see
         applyNotificationHistory. */
      applyNotificationHistory(message.entries ?? []);
      break;

    case 'mpris.update':
      /* Sent when it changes rather than on the status tick, so this redraws
         the widgets and nothing else: a track starting cannot move a window. */
      mprisPlayer = message.player ?? null;
      renderBarsWidgets();
      notifyShellExtensionsState();
      break;

    case 'power.update':
      applyPower(message);
      notifyShellExtensionsState();
      break;

    case 'osk.wanted':
      applyOskWanted(message.wanted === true);
      break;

    /* The lock screen. Nothing here decides any of it: whether the session is
       locked, whether a password was right and when it is over are all the
       compositor's, and this page's whole part is drawing what it is told to
       and saying when it has. See lock.js. */
    case 'session.lock':
      applySessionLock(message.generation, message.can_authenticate !== false);
      break;

    case 'session.lock.error':
      applySessionLockError(message.generation, message.message);
      break;

    case 'session.unlock':
      applySessionUnlock();
      break;

    case 'network.update':
      /* Sent whenever NetworkManager changes its mind, which while a scan is
         running is several times a second. Drawn only while the picker is
         open; see applyNetwork. */
      applyNetwork(message);
      break;

    case 'bluetooth.update':
      applyBluetooth(message);
      break;

    case 'tray.menu':
      /* The compositor fetched the menu; the shell draws exactly what it was
         handed. Only items whose menu this compositor can read send one —
         the rest draw their own window and nothing arrives here. */
      showTrayMenu(message);
      break;

    case 'tray.update':
      /* The whole tray, every time any part of it changes; see the event's own
         note. Nothing else in a tray message can move a window, so this does
         not relayout. */
      applyTray(message.items ?? []);
      /* A tray that changed under an open menu is an application that
         restarted, exited or changed what it is offering, and the menu on
         screen is no longer the menu it published. */
      closeTrayMenu();
      break;

    case 'notification.add':
      showNotification(message);
      break;
    case 'notification.close':
      /* The application withdrew it, so nothing is sent back. */
      dropNotification(message.id, false);
      break;

    case 'session.restore':
      sessionRestored = true;
      restoreSession(message.state);
      break;

    case 'shell.command':
      handleShellCommand(message.command, message.args ?? []);
      /* Most commands rearrange something; saving is debounced, so asking on
         every one of them costs a timer reset. */
      saveSession();
      notifyShellExtensionsState();
      break;

    case 'gesture.begin':
    case 'gesture.update':
    case 'gesture.end':
      handleLiveGesture(message);
      break;

    case 'extensions.list':
      applyShellExtensions(message.extensions ?? []);
      break;

    case 'extensions.changed':
      applyShellExtensions(
        message.extensions ?? [],
        message.changed ?? [],
        message.removed ?? [],
      );
      break;

    case 'error':
      console.error(`viewport: ${message.context}: ${message.message}`);
      /* A refused save is not a console line: the settings panel asked for it
         and is where somebody is looking for the answer. Other errors stay in
         the log, as they have no surface of their own. */
      if (message.context === 'config.save') settingsSaveFailed(message.message);
      break;
  }
}

/* The one listener for every message the compositor sends the page.
 *
 * Nothing about a message can be assumed: `detail` may be missing entirely and
 * `type` may not be a string, so the dispatch is entered only after both are
 * checked — `message.type.startsWith` on a message with no type is a TypeError
 * that silently drops the message and spams uncaught errors. And the dispatch
 * is contained: this page *is* the desktop, so a throw must cost the one
 * message it came with, never the shell.
 *
 * The config case is the one where containment is not enough. It runs
 * third-party widget extension code inline, and if it throws before
 * finishLayoutConfig then the initial-config gate never opens — every later
 * view message would queue in pendingViewReplay forever, the desktop would
 * come up with no windows, and the next config would throw at the same place.
 * So a config that fails part-way is finished anyway: the gate opens and the
 * queued windows come through, however the rest of the config went. */
window.addEventListener('viewport', (event) => {
  const message = event?.detail;
  if (!message || typeof message.type !== 'string') {
    console.error('viewport: dropping a message with no string type');
    return;
  }

  if (!initialConfigReady && message.type.startsWith('view.')) {
    pendingViewReplay.push(message);
    return;
  }

  try {
    dispatchViewport(message);
  } catch (error) {
    console.error(`viewport: ${message.type}: ${error?.message ?? error}`);
    if (message.type === 'config' && !initialConfigReady) {
      try {
        /* Loaded as if the extensions were all in: the ones that did load are
           registered, and finishLayoutConfig falls back to tiling for a layout
           that never got as far as registering itself. */
        finishLayoutConfig(message);
      } catch (recoveryError) {
        console.error(`viewport: config recovery: ${recoveryError?.message ?? recoveryError}`);
      }
    }
  }
});

window.addEventListener('resize', relayoutAll);

/* The page is going away — a reload, or the compositor taking the window down.
 * This is the last moment the pending arrangement can be written; the debounce
 * has not fired and will never fire, because timers do not run after this. */
window.addEventListener('pagehide', flushSessionSave);

/* The desktop is not a web page, whatever it is made of.
 *
 * The shell is drawn by a browser engine, and a browser engine offers its own
 * menu on a right-click — back, reload, view source, save image. On a desktop
 * background that menu is nonsense: there is no page to go back to and nothing
 * to save, and it appears over the windows because it is the engine's own
 * surface rather than anything the compositor placed. Servo's is the one that
 * was noticed, but every backend has one.
 *
 * The right button is the compositor's here — Mod4 and it resize a window —
 * and where it is not, it belongs to whatever the pointer is over. Neither of
 * those is served by a menu about the document.
 *
 * On the document rather than on any element, so it holds for the whole of the
 * shell including anything drawn later, and in the capture phase so that a
 * handler of its own is not required to know about it. */
document.addEventListener('contextmenu', (event) => {
  event.preventDefault();
}, true);

/* A click anywhere else takes an open tray menu down, which is what a menu
 * does everywhere. Rows stop the event themselves, so this only ever sees the
 * clicks that missed.
 *
 * A click on a *window* never reaches here — the compositor gives it to the
 * client — so the menu is also closed when the focus moves, which is what a
 * click on a window causes. Between the two there is no way to leave one
 * stranded. */
document.addEventListener('click', () => {
  closeTrayMenu();
  /* And the clipboard picker, which is a menu in every way that matters: rows
     stop the event themselves, so this only sees the clicks that missed. */
  closeClipboard();
  /* And the launcher, on the same terms: the dialog stops the clicks that act
     — a row chosen, the field clicked for the caret — so what reaches here is
     a click on the desktop beyond it. Closing it also gives the keyboard back
     to the window that had it. */
  closeLauncher();
  /* And the notification centre, on the same terms. Its rows stop the clicks
     that act — forget, and an action button — so what reaches here is a click
     on the list's own background or beyond it. */
  closeNotificationCentre();
  /* And the two radio pickers, on the same terms. Closing them is not only
     tidiness: the network picker stops the scan and the Bluetooth one stops
     the discovery, so one left open by a click that missed is a radio left
     transmitting. The click that opens the network picker — on the bar's
     network module — stops itself for exactly this reason. */
  closeNetworkPicker();
  closeBluetoothPicker();
  /* And the power picker, on the same terms. Its rows stop the clicks that
     act — a profile chosen, or suspend / power off / reboot / quit — so what
     reaches here is a click that missed, and the battery widget that opens
     it stops itself the same way the network module does. */
  closePowerPicker();
  /* And the calendar, on the same terms as the notification centre: it is
     mostly text, so its panel stops the clicks that land on it rather than
     leaving that to rows that mostly are not buttons. What reaches here is a
     click past it — and the click on the clock that opens it stops itself, the
     way the network module's does. */
  closeCalendar();
  /* And the settings panel. Its dialog stops the clicks that act — a switch,
     a field clicked for the caret, Save — so what reaches here is a click on
     the desktop beyond it. Closing it gives the keyboard back, and leaves any
     unconfirmed display change to the compositor's own deadline, which is the
     safe way for it to end. */
  closeSettings();
});

/* Escape closes the topmost open surface.
 *
 * The only global key handler in the shell, and it is here rather than in
 * settings.js for the reason the click above is here: it is a rule about the
 * document, not about one dialog, and a keydown that lands on the body reaches
 * no element's own listener. The topmost key-nav surface goes first — its
 * binding is on its dialog, which this press never reaches — and only when
 * no such surface is up does the settings panel close, which is the one
 * surface with several fields in it, so "get me out of this" has to work
 * from wherever the caret ended up — the fields' own Escape handlers stop
 * the event when they have something to undo, so the first press puts a
 * half-typed number back and the second closes the panel. One press, one
 * surface, always: a held Escape's repeats close nothing, and a press while
 * a picker sits over the panel takes the picker down and leaves the panel.
 *
 * Every other picker is also dismissed by pressing its own chord again,
 * which works because the compositor routes bound chords before the page
 * sees them. */
document.addEventListener('keydown', (event) => {
  if (!isKeyChord(event, 'Escape')) return;
  /* A held Escape repeats; the first press already took the topmost
     surface down, and the repeat must not take the next one with it. */
  if (isRepeatKeydown(event)) return;
  /* The topmost key-nav surface first: its own binding is on its dialog,
     which a keydown that landed on the body never reaches. Only when no
     such surface is up does the settings panel — which binds no key-nav
     of its own, because its fields are the keyboard — close here. One
     press, one surface: never the panel and a picker together. */
  const top = typeof keyNavTop === 'function' ? keyNavTop() : null;
  const dismiss = top ? keyNavState.get(top)?.on?.dismiss : null;
  if (typeof dismiss === 'function') {
    event.preventDefault?.();
    dismiss();
    return;
  }
  if (!settingsOpen) return;
  event.preventDefault?.();
  closeSettings();
});

send({ type: 'output.query' });
/* view.query answers with Config before any view.added replay. Session slots
   are requested first; an extension load may delay only the view half. */
send({ type: 'session.query' });
send({ type: 'view.query' });