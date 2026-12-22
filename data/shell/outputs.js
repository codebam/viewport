/* SPDX-License-Identifier: MIT
 *
 * Outputs and workspaces, and moving between them.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */
/* ------------------------------------------------------------------------
 * Outputs and workspaces
 * --------------------------------------------------------------------- */

function firstOutputName() {
  return outputs.keys().next().value ?? null;
}

/* The layout's own first screen: the leftmost, then topmost, with the name as
 * a tie-breaker. Insertion order is the order the compositor happened to
 * announce heads in — a re-scan, a hotplug or a page restart can hand the
 * same desk back in the other order — so it cannot decide which monitor
 * "first" means. Geometry is part of the layout and does not change under a
 * re-announcement. */
function defaultOutputName() {
  let best = null;
  let bestX = Infinity;
  let bestY = Infinity;
  for (const [name, output] of outputs) {
    const rect = output.rect;
    const x = Number.isFinite(rect?.x) ? rect.x : Infinity;
    const y = Number.isFinite(rect?.y) ? rect.y : Infinity;
    if (best === null
        || x < bestX
        || (x === bestX && (y < bestY || (y === bestY && name < best)))) {
      best = name;
      bestX = x;
      bestY = y;
    }
  }
  return best;
}

/* The output the compositor already records as active. Rust mirrors what the
 * shell last sent on `output.active`, so after a page reload or on the first
 * layout of a session that was already up it is the prior answer rather than
 * today's arrival order. */
function advertisedActiveOutputName() {
  for (const [name, output] of outputs) {
    if (output.info?.active === true) return name;
  }
  return null;
}

/* Which output is active when nothing has chosen one or the chosen one went
 * away. Never Map insertion order. */
function fallbackOutputName() {
  return advertisedActiveOutputName() ?? defaultOutputName();
}

function hostOfWorkspace(n) {
  for (const [name, output] of outputs) {
    if (output.workspace === n) return name;
  }
  return null;
}

function lowestFreeWorkspace() {
  for (const n of sortedWorkspaceIds()) {
    if (hostOfWorkspace(n) === null) return n;
  }
  const made = nextWorkspaceId();
  return made === null ? (sortedWorkspaceIds()[0] ?? 1) : ensureWorkspace(made);
}

function startingWorkspace(name) {
  const configured = [...workspaceRules.entries()]
    .find(([, rule]) => rule.output === name)?.[0];
  const preferred = configured ?? OUTPUT_WORKSPACE[name];
  if (preferred !== undefined && hostOfWorkspace(preferred) === null) {
    return preferred;
  }
  return lowestFreeWorkspace();
}

/* The workspace a newly created output record starts on.
 *
 * A record does not survive a DPMS wake: the compositor announces the output
 * gone (`output.layout` without it) and then back with the same name, so the
 * map entry is the only thing left of the screen that was there. If that
 * workspace has since been taken by another monitor it belongs there now, and
 * a fresh starting workspace is the right answer; a name never seen before
 * comes here with nothing remembered and gets one too. */
function workspaceForOutput(name) {
  const remembered = rememberedOutputWorkspaces.get(name);
  if (remembered !== undefined && hostOfWorkspace(remembered) === null) {
    /* Consumed: the remembered desk is this record's desk now, and the map
     * entry has done its one job. It is deleted rather than left behind —
     * a name that comes and goes (DPMS wake) re-remembers on the way out
     * (syncOutputs), and an entry never deleted leaks the name and, on the
     * next restore, re-serialises a stale workspace for a monitor that has
     * long since been given another one. */
    rememberedOutputWorkspaces.delete(name);
    return remembered;
  }
  /* Stale in the other direction: the remembered desk is hosted elsewhere
   * now, so this entry can never apply again. Drop it rather than carry a
   * name whose desk has moved on. */
  if (remembered !== undefined) rememberedOutputWorkspaces.delete(name);
  return startingWorkspace(name);
}

/* Tracked explicitly rather than derived from focus: switching to an empty
 * workspace focuses nothing, and inferring it would act on the wrong monitor. */
function activeOutputName() {
  if (activeOutput && outputs.has(activeOutput)) return activeOutput;
  return fallbackOutputName();
}

function setActiveOutput(name) {
  if (!name || !outputs.has(name) || activeOutput === name) return;
  activeOutput = name;
  /* The compositor needs this to place new windows and layer surfaces: it
   * would otherwise decide from the cursor, which is wrong after a keyboard
   * focus move. */
  send({ type: 'output.active', name });
  syncGestureCapture();
}

/* Re-dock page-level singleton overlays (and the calendar) onto the surviving
 * active output or updated output coordinates after an output layout change. */
function redockOpenOverlays() {
  if (outputs.size === 0) {
    if (typeof closeTrayMenu === 'function' && typeof trayMenuOpen !== 'undefined'
        && trayMenuOpen !== null) {
      closeTrayMenu();
    }
    if (typeof calendarOpen !== 'undefined' && calendarOpen
        && typeof closeCalendar === 'function') {
      closeCalendar();
    }
    if (typeof closeClipboard === 'function') closeClipboard();
    if (typeof closeLauncher === 'function') closeLauncher();
    if (typeof closeNotificationCentre === 'function') closeNotificationCentre();
    if (typeof closePowerPicker === 'function') closePowerPicker();
    if (typeof closeNetworkPicker === 'function') closeNetworkPicker();
    if (typeof closeBluetoothPicker === 'function') closeBluetoothPicker();
    if (typeof closeSettings === 'function') closeSettings();
    if (typeof hideOsk === 'function') hideOsk();
    if (typeof hideScreencastPicker === 'function' && typeof screencastPick !== 'undefined'
        && screencastPick) {
      hideScreencastPicker();
    }
    if (typeof hideShortcutsPicker === 'function' && typeof shortcutsPick !== 'undefined'
        && shortcutsPick) {
      hideShortcutsPicker();
    }
    if (typeof hideAnrDialog === 'function' && typeof anrId !== 'undefined'
        && (anrId !== 0
          || (typeof anrQueue !== 'undefined' && anrQueue.length > 0))) {
      hideAnrDialog();
    }
    return;
  }
  if (typeof redockTrayMenu === 'function') {
    redockTrayMenu();
  }
  if (typeof calendarOpen !== 'undefined' && calendarOpen
      && typeof positionCalendar === 'function') {
    positionCalendar();
    setOverlay('calendar', calendarEl);
  }
  if (typeof dockToOutput !== 'function') return;
  for (const [el, key] of [
    [clipboardEl, 'clipboard'],
    [launcherEl, 'launcher'],
    [notificationCentreEl, 'notifications-centre'],
    [powerEl, 'power'],
    [networkEl, 'network'],
    [bluetoothEl, 'bluetooth'],
    [settingsEl, 'settings'],
    [oskEl, 'osk'],
    [screencastEl, 'screencast'],
    [anrEl, 'anr'],
  ]) {
    if (!el || el.hidden) continue;
    dockToOutput(el);
    if (el === screencastEl && typeof reportScreencastRect === 'function') {
      const picking = (typeof screencastPick !== 'undefined' && screencastPick)
        || (typeof shortcutsPick !== 'undefined' && shortcutsPick);
      if (el.children[0] && (picking || overlays.has(key))) {
        reportScreencastRect(el.children[0]);
      }
      continue;
    }
    if (overlays.has(key) && el.children[0]) {
      const prev = overlays.get(key)?.[0];
      setOverlay(key, el.children[0], {
        passthrough: Boolean(prev?.passthrough),
        blur: Boolean(prev?.blur),
        keepFocus: Boolean(prev?.keep_focus),
      });
    }
  }
}

/* What the settings panel's Displays section draws from `physicalOutputs`,
 * including mirrors and switched-off heads. Stable across the layer-shell
 * announcements that leave every display alone. */
function physicalOutputsSignature(list) {
  const rawList = Array.isArray(list) ? list : [];
  const entries = [];
  for (const info of rawList) {
    if (!info || typeof info.name !== 'string' || info.name === '') continue;
    entries.push([
      info.name, info.model ?? null, info.enabled !== false,
      info.role ?? null, info.mirror_source ?? null, info.vrr ?? null,
      info.scale ?? null, info.transform ?? null,
      info.x, info.y, info.width, info.height,
      info.pixel_width ?? null, info.pixel_height ?? null,
      info.physical_width_mm ?? null, info.physical_height_mm ?? null,
      info.hdr === true, info.hdr_capable === true, info.active === true,
      Array.isArray(info.modes) ? info.modes.map((mode) => [
        mode?.width, mode?.height, mode?.refresh,
        mode?.preferred === true, mode?.current === true,
      ]) : null,
    ]);
  }
  return JSON.stringify(entries);
}

function setInlineStyle(style, name, value) {
  if (style[name] !== value) style[name] = value;
}

function setInlineProperty(style, name, value) {
  if (style.getPropertyValue(name) !== value) style.setProperty(name, value);
}

function syncOutputs(list) {
  const rawList = Array.isArray(list) ? list : [];
  physicalOutputs.clear();
  for (const info of rawList) {
    if (info && typeof info.name === 'string' && info.name !== '') {
      physicalOutputs.set(info.name, { name: info.name, info });
    }
  }
  list = rawList.filter((info) => info && typeof info.name === 'string' && info.name !== ''
    && info.enabled !== false && info.role !== 'mirror-sink'
    && Number.isFinite(info.x) && Number.isFinite(info.y)
    && Number.isFinite(info.width) && Number.isFinite(info.height)
    && info.width > 0 && info.height > 0);
  const seen = new Set();

  for (const info of list) {
    seen.add(info.name);
    let output = outputs.get(info.name);

    if (!output) {
      const fragment = desktopTemplate.content.cloneNode(true);
      const el = fragment.querySelector('.desktop');
      output = {
        /* The output's own name, so code holding the record does not have to
           be handed the key separately. */
        name: info.name,
        el,
        windowsEl: el.querySelector('.windows'),
        /* The film element this output's desktop carries, if it has one. A
           config message can arrive before the monitor does, so the source it
           should be playing is applied below rather than in the handler that
           named it. */
        wallpaperEl: el.querySelector('.wallpaper-media')
          || el.querySelector('video'),
        /* Notifications stack in this output's own corner — the shell draws
           each one over the output of the window it came from, not over some
           global one. */
        notificationsEl: el.querySelector('.notifications'),
        statusOsdEl: el.querySelector('.status-osd'),
        barEl: el.querySelector('.bar'),
        emptyEl: el.querySelector('.empty'),
        workspacesEl: el.querySelector('.workspaces'),
        taskbarEl: el.querySelector('.taskbar'),
        modeEl: el.querySelector('.mode'),
        modules: {
          tray: el.querySelector('.tray'),
          dnd: el.querySelector('.dnd'),
          clock: el.querySelector('.clock'),
          cpu: el.querySelector('.cpu'),
          memory: el.querySelector('.memory'),
          load: el.querySelector('.load'),
          disk: el.querySelector('.disk'),
          net: el.querySelector('.net'),
        },
        barHidden: barMode !== 'visible',
        /* Whether the bar was on screen last time the layout was applied, so
           that revealing it can be told from leaving it revealed. Only the
           entrance animation reads it; see the note in geometry.js. */
        barShown: false,
        workspace: 0,
      };
      /* Both names are the same element: the media helpers read the short
         one, and the record reads the longer spelling of what it is. */
      output.wallpaperMediaEl = output.wallpaperEl;
      el.dataset.output = info.name;
      /* The network module answers a click by opening the network picker, the
         way the battery widget opens the profile list. Wired here because this
         is the shipped markup's own element — a `bar_items` override builds its
         own and wires them through `wireWidget`, which does the same thing.
         The click is stopped so that the document listener that closes every
         picker does not close the one it just opened. */
      if (output.modules.net) {
        output.modules.net.addEventListener('click', (e) => {
          e.stopPropagation?.();
          toggleNetworkPicker();
        });
      }
      /* And the clock answers a click by opening the calendar under itself,
         wired here for the same reason and on the same terms — a `bar_items`
         override builds its own clock and wires it through `wireWidget`. The
         element goes with the call so the panel hangs off this output's clock:
         the shell is one page across every monitor, and "the clock" is not a
         single thing on a desk with two of them. */
      if (output.modules.clock) {
        output.modules.clock.title = 'calendar';
        output.modules.clock.addEventListener('click', (e) => {
          e.stopPropagation?.();
          toggleCalendar(output.modules.clock);
        });
      }
      el.addEventListener('mouseenter', () => setActiveOutput(info.name));
      outputsEl.append(el);
      outputs.set(info.name, output);
      /* A film set before this output existed still belongs on it. The helper
         lives with the rest of the wallpaper handling in commands.js; a
         custom shell without one simply leaves the element empty. */
      if (typeof syncOutputWallpaper === 'function') {
        syncOutputWallpaper(output);
      }
      if (output.wallpaperEl
          && typeof applyWallpaperMediaTo === 'function') {
        applyWallpaperMediaTo(output.wallpaperEl, wallpaperVideoSrc);
      }
      /* A wallpaper extension selected before this monitor arrived belongs on
         it too — the page-level default or this output's own override. */
      if (typeof applyStoredWallpaperExtension === 'function') {
        applyStoredWallpaperExtension(output);
      }
      /* Mount active per-output user shell extensions onto this monitor. */
      if (typeof mountExtensionsForOutput === 'function') {
        mountExtensionsForOutput(output);
      }
      output.workspace = workspaceForOutput(info.name);
    }

    /* The whole of what the compositor said about this monitor, kept as it
       arrived. The fields below are the ones the desktop lays out from; this
       is for the settings panel, which needs the mode list, the scale, the
       rotation and the model name — none of which the layout has any use for,
       and all of which would otherwise be dropped on the floor between the
       message arriving and the desktop being drawn. */
    output.info = info;

    /* Kept as numbers as well as CSS: anything that has to report a position
       back to the compositor needs the layout coordinates, and reading them
       back out of a style string is a parser nobody needs. */
    output.rect = {
      x: info.x, y: info.y, width: info.width, height: info.height,
    };

    const style = output.el.style;
    setInlineStyle(style, 'left', `${info.x}px`);
    setInlineStyle(style, 'top', `${info.y}px`);
    setInlineStyle(style, 'width', `${info.width}px`);
    setInlineStyle(style, 'height', `${info.height}px`);
    if (statusOsdOutput === info.name && !output.statusOsdEl.hidden) {
      setOverlay(`osd:${info.name}`, output.statusOsdEl, { passthrough: true });
    }

    const hdr = info.hdr === true;
    if (output.hdr !== hdr) {
      output.hdr = hdr;
      output.el.classList.toggle('hdr', hdr);
    }
    output.hdrCapable = info.hdr_capable === true;

    /* Panels reserve space through layer-shell exclusive zones; the compositor
       reports what is left. Expressed as insets so the bar and the tiling area
       shift together and everything downstream keeps measuring elements as
       before. Older compositor builds omit the fields — treat that as nothing
       reserved rather than collapsing the desktop to zero. */
    const usable = {
      x: Number.isFinite(info.usable_x) ? info.usable_x : info.x,
      y: Number.isFinite(info.usable_y) ? info.usable_y : info.y,
      width: Number.isFinite(info.usable_width) && info.usable_width >= 0
        ? info.usable_width : info.width,
      height: Number.isFinite(info.usable_height) && info.usable_height >= 0
        ? info.usable_height : info.height,
    };
    setInlineProperty(style, '--rsv-left',
      `${Math.max(0, usable.x - info.x)}px`);
    setInlineProperty(style, '--rsv-top',
      `${Math.max(0, usable.y - info.y)}px`);
    setInlineProperty(style, '--rsv-right',
      `${Math.max(0, (info.x + info.width) - (usable.x + usable.width))}px`);
    setInlineProperty(style, '--rsv-bottom',
      `${Math.max(0, (info.y + info.height) - (usable.y + usable.height))}px`);
  }

  for (const [name, output] of outputs) {
    if (seen.has(name)) continue;
    /* A film on a monitor that is being unplugged has nowhere left to draw:
       stop it and release the decoder instead of leaving it playing for a
       removed element. */
    if (output.wallpaperEl
        && typeof applyWallpaperMediaTo === 'function') {
      applyWallpaperMediaTo(output.wallpaperEl, null);
    }
    /* The wallpaper extension this output was running comes down with it. */
    if (typeof clearOutputWallpaperExtension === 'function') {
      clearOutputWallpaperExtension(output);
    }
    /* Cleanly unmount per-output user shell extensions before removing DOM. */
    if (typeof unmountExtensionsForOutput === 'function') {
      unmountExtensionsForOutput(output);
    }
    /* And so does every custom widget mounted on its bar. The element is
       about to be removed, and destroy is the only hook a widget gets to
       stop what mount started — a timer, an observer, a live subscription,
       the contract's own words. The wallpaper extension, the film and the
       calendar in this same loop are each cleared for exactly this reason;
       without this, an unplugged monitor leaves every widget it carried
       running whatever mount left behind, and a replug mounts a fresh
       instance beside it. `widgetsEls` is the bar's widget-slot list, which
       covers the bar_widgets placement and the custom entries of a
       bar_items override alike. */
    if (typeof clearCustomWidget === 'function') {
      for (const el of output.widgetsEls ?? []) clearCustomWidget(el);
    }
    /* A calendar hanging off this output's clock has to come down with it.
       closeCalendarOff is otherwise only reached from the per-output relayout
       in geometry.js, and that never visits an output this loop has dropped:
       the calendar, its overlay rectangle and its detached anchor would
       outlive the screen and go on being painted over the windows. Before
       `outputs.delete` so the active-output fallback inside it still sees this
       name. */
    closeCalendarOff(output);
    output.el.remove();
    /* Remembered before the record and its workspace field are dropped: the
       name comes back on the next wake and with it the desk that was here. */
    rememberedOutputWorkspaces.set(name, output.workspace);
    outputs.delete(name);
    if (typeof resetPanelSparkline === 'function') resetPanelSparkline(output);
    if (statusOsdOutput === name) {
      clearTimeout(statusOsdTimer);
      statusOsdTimer = null;
      statusOsdOutput = null;
    }
    /* Before the rectangles are dropped, because moving a notification to a
       screen that is still there is what reports the new one. */
    rehomeNotifications(name);
    /* And whatever this monitor had floating goes with it. Nothing else would
       ever clear it: the reports are per output and this output is gone. */
    dropOverlaysForOutput(name);
    if (activeOutput === name) activeOutput = null;
  }

  /* A removed output may have been the one carrying the panel-drive widget;
     re-evaluate the timer and rings now rather than waiting for a surviving
     bar's render (there may be none when the last output goes). */
  if (typeof syncPanelWidget === 'function') syncPanelWidget();

  const fallback = firstOutputName();
  if (activeOutput !== null && !outputs.has(activeOutput)) activeOutput = null;
  if (activeOutput === null) {
    const chosen = fallbackOutputName();
    if (chosen !== null) setActiveOutput(chosen);
  }
  for (const [, floating, view] of specialEntries()) {
    if (outputs.has(view.specialOutput)) continue;
    view.specialOutput = fallback;
    const output = outputs.get(fallback);
    if (output) floating.workspace = output.workspace;
    /* A pinned window is visible on whatever output it lands on; every other
       special is hidden when the output it was shown on goes away, so it does
       not reappear somewhere it was never toggled onto. */
    if (view.special && view.special !== 'pinned') view.specialHidden = true;
  }

  redockOpenOverlays();
  relayoutAll();
}

/* A workspace lives on exactly one output at a time. Asking for one already
 * elsewhere moves focus there rather than creating a second copy — otherwise
 * each monitor grows its own "workspace 1". */
function switchWorkspace(name, n, preferConfiguredOutput = true) {
  let output = outputs.get(name);
  n = ensureWorkspace(Number(n));
  if (!output || n === null) return;

  /* Asking for the workspace you are already on takes you back to the one
     before it — sway's workspace_auto_back_and_forth. The same key becomes a
     toggle between two workspaces, which is most of what switching is: you
     were somewhere, you looked at something else, you want to go back, and you
     should not have to remember where you came from to do it. */
  if (output.workspace === n && output.previous != null &&
      output.previous !== n) {
    n = output.previous;
  }

  const host = hostOfWorkspace(n);
  if (host !== null && host !== name) {
    setActiveOutput(host);
    focusFirstOn(host);
    return;
  }
  const preferred = workspaceRule(n).output;
  if (preferConfiguredOutput && host === null
      && preferred !== undefined && outputs.has(preferred)) {
    name = preferred;
    output = outputs.get(name);
  }
  if (output.workspace === n) return;

  output.previous = output.workspace;
  output.workspace = n;
  workspaceHomes.set(n, name);
  setActiveOutput(name);

  /* What was on screen before the switch, so the windows that arrive can be
     faded in and the ones this workspace shares with the last are left alone. */
  const before = new Set(renderedIds);
  relayoutAll();
  fadeInArrivals(before);

  focusFirstOn(name);
  saveSession();
}

/* Straight to the previous workspace, whatever it was. The same thing the
 * repeated switch does, for a binding of its own. */
function workspaceBack(name) {
  const output = outputs.get(name);
  if (!output || output.previous == null) return;
  switchWorkspace(name, output.previous);
}

/* One workspace on from the current (`delta` 1) or back (`delta` -1), wrapping
 * through the current catalog. The thumb-button gesture: forward to the next
 * workspace, back to the previous — browser back/forward, but for desktops. */
function stepWorkspace(name, delta) {
  const output = outputs.get(name);
  if (!output) return;
  const ids = sortedWorkspaceIds();
  const at = ids.indexOf(output.workspace);
  if (at < 0 || ids.length === 0) return;
  const next = (at + Math.sign(delta) + ids.length) % ids.length;
  switchWorkspace(name, ids[next]);
}

function focusFirstOn(name) {
  const output = outputs.get(name);
  if (!output) return;
  const ids = idsOf(output.workspace);
  send(ids.length > 0
    ? { type: 'view.focus', id: ids[0] }
    : { type: 'shell.focus' });
}

/* ------------------------------------------------------------------------
 * Workspaces, as everything outside the shell sees them
 * --------------------------------------------------------------------- */

/* The workspaces are the shell's: nothing else knows how many there are, which
 * is showing or what is on them. `ext-workspace-v1` is a client — waybar's
 * `ext/workspaces` module, an overview panel, anything — asking to be told, and
 * the compositor can only relay what arrives here as `workspace.list`. A shell
 * that never sends it publishes an empty world, which is what a bar with no
 * workspace buttons on it looks like.
 *
 * The catalog is sent, including empty workspaces explicitly created by an
 * external client. Otherwise a successful create would immediately disappear.
 *
 * The whole list every time, per the message: the shell already has it, and
 * reconciling two halves of one is how they drift apart. */
function workspaceList() {
  const shown = new Map(); // workspace -> output showing it
  for (const [name, output] of outputs) {
    shown.set(output.workspace, name);
    workspaceHomes.set(output.workspace, name);
  }

  return sortedWorkspaceIds().map((n) => {
    const workspace = { id: String(n), name: workspaceCatalog.get(n) ?? String(n) };
    /* The group it goes in. Where it is now if it is anywhere, and where it
       was last if it is not; a home on a monitor that has since been unplugged
       is no home at all, so it goes out ungrouped rather than into a group for
       a screen that is gone. */
    const home = shown.get(n) ?? workspaceHomes.get(n);
    if (home !== undefined && outputs.has(home)) workspace.output = home;
    if (shown.has(n)) workspace.active = true;
    /* The protocol's third state: it exists, it is not showing, and nothing on
       it is asking for attention. */
    else workspace.hidden = true;
    return workspace;
  });
}

/* What was last published, so an unchanged list costs nothing. This runs from
 * relayoutAll(), which a divider drag runs once per mousemove — and a workspace
 * list on the wire per mousemove is a bar redrawn sixty times a second to say
 * the same thing. */
let lastWorkspaceList = null;

function publishWorkspaces() {
  const list = workspaceList();
  const wire = JSON.stringify(list);
  if (wire === lastWorkspaceList) return;
  lastWorkspaceList = wire;
  send({ type: 'workspace.list', workspaces: list });
}

/* A client outside the shell asked for something, through `ext-workspace-v1`.
 *
 * Requests are of the shell, not of the compositor: nothing has happened yet
 * when this arrives, and whatever is decided here shows up in the next
 * `workspace.list` — which is what the asking bar redraws from.
 *
 * A monitor always shows one workspace, so deactivate remains meaningless.
 * Create and remove edit the catalog; removal is limited to an empty inactive
 * workspace so no window or monitor is silently moved. */
function removeWorkspace(n) {
  if (!workspaceCatalog.has(n) || hostOfWorkspace(n) !== null) return false;
  /* Hyprland's `persistent`: the workspace stays even when it is empty, which
     is what a bar watching it needs. */
  if (workspaceRules.get(n)?.persistent === true) return false;
  for (const [id] of views) {
    if (workspaceOf(id) === n) return false;
  }
  workspaceCatalog.delete(n);
  workspaces.delete(n);
  workspaceHomes.delete(n);
  workspaceRuntime.delete(n);
  scrollOffsets.delete(n);
  fullscreens.delete(n);
  maximized.delete(n);
  canvasViewports.delete(n);
  canvasSlots = canvasSlots.filter((slot) => slot.workspace !== n);
  for (const output of outputs.values()) {
    if (output.previous === n) output.previous = null;
  }
  relayoutAll();
  saveSession();
  return true;
}

function workspaceRequested(message) {
  const n = Number(message.id);
  const wanted = validWorkspaceId(n) && workspaceCatalog.has(n);

  switch (message.action) {
    case 'activate': {
      if (!wanted) return;
      /* A workspace some monitor is already showing is activated by going to
         that monitor. Not through switchWorkspace(): asking it for the
         workspace an output is already on is the back-and-forth gesture, and a
         bar's second click on the workspace it is highlighting would take you
         somewhere else entirely. */
      const host = hostOfWorkspace(n);
      if (host !== null) {
        setActiveOutput(host);
        focusFirstOn(host);
        return;
      }
      /* Otherwise it arrives on whichever monitor is active, which is what
         someone clicking a bar button meant by it. */
      switchWorkspace(activeOutputName(), n);
      break;
    }

    /* "Put this workspace on that screen", which for this shell is the same
       act as showing it there. If it is already on another output, exchange
       the two outputs' workspaces so neither monitor is left with nothing. */
    case 'assign': {
      if (!wanted || !outputs.has(message.output)) return;
      const target = outputs.get(message.output);
      if (target.workspace === n) return;
      const host = hostOfWorkspace(n);
      if (host === null) {
        /* Assign names an explicit protocol target; configured homes are only
         * defaults for ordinary activation. */
        switchWorkspace(message.output, n, false);
        break;
      }
      const source = outputs.get(host);
      const displaced = target.workspace;
      source.previous = source.workspace;
      target.previous = target.workspace;
      source.workspace = displaced;
      target.workspace = n;
      workspaceHomes.set(displaced, host);
      workspaceHomes.set(n, message.output);
      setActiveOutput(message.output);
      relayoutAll();
      focusFirstOn(message.output);
      saveSession();
      break;
    }

    case 'create': {
      if (!outputs.has(message.output)) return;
      const id = nextWorkspaceId();
      if (id === null || ensureWorkspace(id, message.name) === null) return;
      workspaceHomes.set(id, message.output);
      relayoutAll();
      saveSession();
      break;
    }

    case 'remove':
      if (wanted) removeWorkspace(n);
      break;

    case 'deactivate':
      break;

    default:
      console.warn('workspace request this shell has no answer for:',
        message.action);
  }
}

/* Move to the monitor in a direction, even if it has no windows.
 *
 * The compositor falls through to this when directional focus finds no window
 * that way — matching sway, where Mod4+l from the rightmost window on the left
 * monitor lands you on the right monitor whether or not anything is open
 * there. Outputs are compared by their layout rects, which the compositor
 * already sends us. */
/* Nearest output in a direction, by layout rect. */
function adjacentOutput(direction) {
  const current = outputs.get(activeOutputName());
  if (!current) return null;

  const from = current.el.getBoundingClientRect();
  const axis = (direction === 'left' || direction === 'right') ? 'x' : 'y';
  const forward = direction === 'right' || direction === 'down';

  let best = null;
  let bestDistance = Infinity;

  for (const [name, output] of outputs) {
    if (output === current) continue;

    const rect = output.el.getBoundingClientRect();
    const delta = axis === 'x' ? rect.left - from.left : rect.top - from.top;
    if (forward ? delta <= 0 : delta >= 0) continue;

    const distance = Math.abs(delta);
    if (distance < bestDistance) {
      best = name;
      bestDistance = distance;
    }
  }
  return best;
}

/* Move to another monitor, by direction or by name.
 *
 * A direction is what a keybinding sends, and it is the right thing for a key:
 * "the screen to my left" is what someone means when they press it, and it
 * follows the monitors being rearranged without anything being rebound.
 *
 * A name is for everything that is not a person. Anything driving the shell
 * over IPC knows which monitor it wants and has no way to work out the
 * direction to it — the layout rects are here, not there — and a benchmark
 * that has to guess `right` and hope the monitors are side by side is one that
 * silently measures the wrong screen when they are stacked. */
function focusOutputDirection(direction) {
  const best = outputs.has(direction) ? direction : adjacentOutput(direction);
  if (best === null) return;

  setActiveOutput(best);
  /* Say which output this is, even when nothing moved.
   *
   * setActiveOutput stays quiet about a move to the output that is already
   * active, which is right for the case it was written for — it runs on every
   * pointer crossing — but it leaves anything driving this over IPC unable to
   * tell "already there" from "ignored". The compositor's own record of the
   * active output starts empty and is written by nothing but this message, so
   * a caller asking for the output the shell happens to have started on waits
   * for a confirmation that is never coming. That is one message per explicit
   * focus, which is not a rate anything cares about. */
  send({ type: 'output.active', name: best });
  focusFirstOn(best);
}

/* Carry the focused window to the monitor in a direction, onto whatever
 * workspace that monitor is showing. Used when the window is already at the
 * edge of its own workspace's tree — sway's behaviour. */
function moveViewToOutput(id, direction) {
  dissolveSwallow(id);
  const target = adjacentOutput(direction);
  if (target === null) return false;

  const output = outputs.get(target);
  if (!output) return false;

  /* Before the window leaves the tree it is in, because that is what says
     which workspace it is on. */
  const from = workspaceOf(id);

  removeLeaf(id);
  const leaf = newLeaf(id);
  workspaceRoot(output.workspace).children.push(leaf);

  /* Fullscreen is recorded per workspace, and carrying a window to the next
     monitor carries it onto that monitor's workspace — so the record has to
     travel, exactly as it does in moveViewToWorkspace(). Left behind, the
     workspace it came from goes on hiding its bar and drawing its layout
     around a window that is on another screen. */
  if (from !== null && fullscreens.get(from) === id) {
    fullscreens.delete(from);
    fullscreens.set(output.workspace, id);
  }
  if (from !== null && maximized.get(from) === id) {
    maximized.delete(from);
    maximized.set(output.workspace, id);
  }

  treeGeneration++;

  setActiveOutput(target);
  relayoutAll();
  /* Focus follows the window, as it does when moving within a workspace. */
  send({ type: 'view.focus', id });
  return true;
}

/* Mod4+Shift+N. Defers to moveViewToWorkspace() rather than moving the leaf
 * itself.
 *
 * It used to find the window with findLeaf(), which only walks the tiling tree
 * — so for a floating window it found nothing and returned, and the binding
 * did nothing at all. Dragging the same window between thumbnails in the
 * overview worked, because that path already called moveViewToWorkspace().
 * Two ways to move a window to a workspace, one of which handled half the
 * windows. Now there is one. */
function moveToWorkspace(n) {
  if (selectedIds.size > 0) {
    const ids = Array.from(selectedIds);
    let moved = false;
    for (const id of ids) {
      if (moveViewToWorkspace(id, n)) moved = true;
    }
    if (moved) relayoutAll();
  } else if (focusedId != null) {
    if (moveViewToWorkspace(focusedId, n)) {
      relayoutAll();
    }
  }
}
