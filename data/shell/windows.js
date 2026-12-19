/* SPDX-License-Identifier: MIT
 *
 * The window lifecycle: added, focused, closed, floated, fullscreened.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */
/* ------------------------------------------------------------------------
 * Windows
 * --------------------------------------------------------------------- */

/* A window's title, as the shell carries it where it is shown at all.
 *
 * There is no titlebar: the window template is a border and a hole, and
 * the compositor requests server-side decorations so clients draw none
 * either. The places a title *is* shown are the `.tab` buttons in a
 * tabbed/stacked strip (tiling.js) and the taskbar buttons (bar.js).
 * Both ellipsise in CSS, so both carry the full text in `title` and
 * `aria-label` — set here, once, at the moment the view is created, and
 * again whenever `view.props` changes it (commands.js calls this).
 * Setting it on the window element too gives a screen reader pointed
 * at the window itself the title, not the truncated tab text.
 *
 * Exported as `syncWindowTitleForTest` purely so the harness can check
 * the tooltip without building a whole tabbed group; the function itself
 * is the production path. */
function syncWindowTitle(view) {
  if (!view || !view.el) return;
  const full = view.title || view.app_id || '';
  /* The element itself is the accessible name: a screen reader pointed
     at the window reads the title, not the truncated tab text. */
  view.el.title = full;
  view.el.setAttribute?.('aria-label', full);
}

/* Make a window floating or tiled.
 *
 * The two are mutually exclusive: a floating window is not in the tree at all,
 * so switching means moving it between the two representations rather than
 * setting a flag. Its rect is remembered while tiled, so toggling back and
 * forth returns it to where it was. */
const MAX_PSEUDO_DIMENSION = 32768;

/* The window the compositor is dragging, while a `layout.move.delta` stream is
 * running. The drag ends at `layout.drag.end`, which is when a drop on a group
 * is decided — see finishWindowDrag in tiling.js. */
let draggedWindowId = null;

function safePseudoDimensions(value) {
  if (!value || typeof value !== 'object') return null;
  const width = Number(value.width);
  const height = Number(value.height);
  if (!Number.isFinite(width) || !Number.isFinite(height)
      || width <= 0 || height <= 0) return null;
  return {
    width: Math.max(1, Math.min(MAX_PSEUDO_DIMENSION, Math.round(width))),
    height: Math.max(1, Math.min(MAX_PSEUDO_DIMENSION, Math.round(height))),
  };
}

function preferredPseudoDimensions(view, rule = null) {
  return safePseudoDimensions({
    width: Number.isFinite(rule?.width) ? rule.width
      : Math.max(1, view.naturalWidth || view.minWidth || 1),
    height: Number.isFinite(rule?.height) ? rule.height
      : Math.max(1, view.naturalHeight || view.minHeight || 1),
  });
}

/* Reconcile client-raised minimums reported via `view.configured` for floating
 * and pseudotiled windows so DOM measurement and compositor configure settle in
 * one pass instead of oscillating against stale size floors. */
function handleViewConfigured(id, width, height) {
  if (!Number.isFinite(width) || !Number.isFinite(height)
      || width <= 0 || height <= 0) return false;
  const view = views.get(id);
  if (!view || isFullscreen(id) || isMaximized(id)) return false;

  let changed = false;
  const floating = floatingOf(id);
  if (floating) {
    if (width > floating.width) {
      view.minWidth = Math.max(view.minWidth, width);
      floating.width = width;
      changed = true;
    }
    if (height > floating.height) {
      view.minHeight = Math.max(view.minHeight, height);
      floating.height = height;
      changed = true;
    }
    if (changed) {
      if (view.minWidth > 0) view.el.style.minWidth = `${view.minWidth}px`;
      if (view.minHeight > 0) view.el.style.minHeight = `${view.minHeight}px`;
    }
    return changed;
  }

  if (view.pseudotile) {
    if (width > view.pseudotile.width) {
      view.minWidth = Math.max(view.minWidth, width);
      view.pseudotile.width = width;
      changed = true;
    }
    if (height > view.pseudotile.height) {
      view.minHeight = Math.max(view.minHeight, height);
      view.pseudotile.height = height;
      changed = true;
    }
    if (changed) {
      if (view.minWidth > 0) view.el.style.minWidth = `${view.minWidth}px`;
      if (view.minHeight > 0) view.el.style.minHeight = `${view.minHeight}px`;
    }
  }
  return changed;
}

function togglePseudotile(id) {
  const view = views.get(id);
  const ws = workspaceOf(id);
  const wsMode = layoutModeOf(ws);
  if (!view || isFloating(id) || view.special || isFullscreen(id)
      || view.parent != null
      || (wsMode !== 'tiling' && wsMode !== 'scrolling')) return;
  view.pseudotile = view.pseudotile ? null : preferredPseudoDimensions(view);
  relayoutAll();
  saveSession();
}

/* End a swallow before either participant changes model or location. The one
 * not being changed regains the exact replaced leaf; the changed one is put
 * beside it so the caller can continue through its ordinary path. */
function dissolveSwallow(id) {
  const view = views.get(id);
  if (!view) return;
  if (view.swallowParent != null) {
    const parentId = view.swallowParent;
    const parent = views.get(parentId);
    const found = findLeaf(id);
    const leaf = found?.leaf ?? view.swallowLeaf;
    if (parent) parent.swallowChild = null;
    view.swallowParent = null;
    view.swallowLeaf = null;
    if (parent && found) {
      leaf.id = parentId;
      found.parent.children.push(newLeaf(id));
    } else if (parent && view.swallowWorkspace != null) {
      workspaceRoot(view.swallowWorkspace).children.push(newLeaf(parentId));
    }
    view.swallowWorkspace = null;
    return;
  }
  if (view.swallowChild != null) {
    const childId = view.swallowChild;
    const child = views.get(childId);
    const found = child ? findLeaf(childId) : null;
    if (child) {
      child.swallowParent = null;
      child.swallowLeaf = null;
      child.swallowWorkspace = null;
    }
    view.swallowChild = null;
    view.swallowWorkspace = null;
    if (found) found.parent.children.push(newLeaf(id));
  }
}

function trySwallow(id, ancestors, rule, compositorFloating, target = activeWorkspace()) {
  const child = views.get(id);
  const wsMode = layoutModeOf(target);
  if (!child || compositorFloating || child.parent != null || rule?.swallow === false
      || rule?.floating === true || specialName(rule) !== null
      || rule?.pinned === true || Number.isFinite(rule?.workspace)
      || (wsMode !== 'tiling' && wsMode !== 'scrolling')) return false;

  for (const parentId of Array.isArray(ancestors) ? ancestors : []) {
    const parent = views.get(parentId);
    if (!parent || !parent.swallow || parent.parent != null || parent.swallowChild != null
        || isFloating(parentId) || parent.special || isFullscreen(parentId)) continue;
    const found = findLeaf(parentId);
    if (!found) continue;
    found.leaf.id = id;
    parent.swallowChild = id;
    parent.swallowWorkspace = found.workspace;
    child.swallowParent = parentId;
    child.swallowLeaf = found.leaf;
    child.swallowWorkspace = found.workspace;
    return true;
  }
  return false;
}

function setFloating(id, floating, rect = null) {
  const view = views.get(id);
  if (!view) return;
  if (!floating && view.special) return;

  dissolveSwallow(id);

  const workspace = workspaceOf(id);
  if (workspace === null) return;

  if (floating) {
    if (isFloating(id)) return;
    removeLeaf(id);

    const output = outputs.get(hostOfWorkspace(workspace) ?? activeOutputName());
    const gaps = floatGapsOf(workspace);
    const measured = output?.windowsEl?.getBoundingClientRect?.();
    const outer = measured && Number.isFinite(measured.width)
        && Number.isFinite(measured.height) && measured.width > 0 && measured.height > 0
      ? measured
      : { width: 800, height: 600 };
    /* The work area floating windows are placed in: the reserved area — the
       output less its bars, which is what `.windows` already is — inset by the
       workspace's `float_gaps`. Hyprland's own rule, and the reason a desktop
       can keep dialogs clear of a bar or a dock without moving every tiled
       window on the workspace. */
    const area = {
      left: gaps.left,
      top: gaps.top,
      width: Math.max(1, outer.width - gaps.left - gaps.right),
      height: Math.max(1, outer.height - gaps.top - gaps.bottom),
    };

    /* Positions are relative to the tiling area of the output, since that is
       the element a floating window is absolutely positioned inside — not the
       page. Using page coordinates here would offset every dialog on the second
       monitor by the width of the first. */
    const rawWidth = Number.isFinite(rect?.width) && rect.width > 0
      ? rect.width
      : (Number.isFinite(view.naturalWidth) && view.naturalWidth > 0 ? view.naturalWidth : 640);
    const rawHeight = Number.isFinite(rect?.height) && rect.height > 0
      ? rect.height
      : (Number.isFinite(view.naturalHeight) && view.naturalHeight > 0 ? view.naturalHeight : 480);
    const width = Math.max(1, Math.min(rawWidth, area.width));
    const height = Math.max(1, Math.min(rawHeight, area.height));

    view.floating = {
      workspace,
      /* Centred in that work area. A dialog that opens in a corner reads as a
         glitch, and the client never says where it wants to be. */
      x: Number.isFinite(rect?.x) ? rect.x : Math.round(area.left + (area.width - width) / 2),
      y: Number.isFinite(rect?.y) ? rect.y : Math.round(area.top + (area.height - height) / 2),
      width: Math.round(width),
      height: Math.round(height),
    };
  } else {
    if (!isFloating(id)) return;
    view.floating = null;

    /* Inline geometry would otherwise fight flexbox once it is back in the
       tree. */
    Object.assign(view.el.style, { left: '', top: '', width: '', height: '' });
    view.el.classList.remove('floating');

    insertLeaf(workspace, id);
  }

  treeGeneration++;
  relayoutAll();
}

function toggleFloating(id) {
  if (id == null) return;
  setFloating(id, !isFloating(id));
}

/* Drag a window, in response to Mod4 + left drag reported by the compositor.
 *
 * A tiled window has no position of its own, so dragging one floats it where
 * it already is and carries on from there — which is what sway does, and the
 * only reading of the gesture that does anything: the alternative was to
 * ignore the drag entirely, which is what happened before. */
function moveByDelta(id, dx, dy) {
  if (!Number.isFinite(dx) || !Number.isFinite(dy)) return;
  /* On the canvas the window already has a rectangle of its own — every window
     there does — so the drag edits that rather than floating anything. Floating
     it instead would write a rect the canvas does not read, which is a window
     that does not move however far it is dragged. */
  if (canvasDragBy(id, dx, dy)) return;

  if (!floatingOf(id)) {
    const view = views.get(id);
    const workspace = workspaceOf(id);
    if (!view || workspace === null) return;

    /* Where it is now, so it does not jump on the first pixel of the drag.
       The frame rather than the hole: a floating rect describes the window
       element, borders and all. */
    const rect = view.el.getBoundingClientRect();
    const area = windowsAreaOf(workspace);
    const snapped = area && Number.isFinite(rect?.left) && Number.isFinite(rect?.top)
      && Number.isFinite(rect?.width) && Number.isFinite(rect?.height)
      ? edgeSnapRect(rect.left - area.left, rect.top - area.top, rect.width, rect.height)
      : null;
    setFloating(id, true, snapped
      ? {
        x: snapped.x,
        y: snapped.y,
        width: Math.max(1, snapped.width),
        height: Math.max(1, snapped.height),
      }
      : null);
  }

  const floating = floatingOf(id);
  if (!floating) return;
  draggedWindowId = id;

  /* Follow the pointer exactly for the duration of the drag; the class is
     dropped once the window stops moving. */
  const view = views.get(id);
  view?.el.classList.add('dragging');
  clearTimeout(view?.dragTimer);
  if (view) {
    view.dragTimer = setTimeout(
      () => view.el.classList.remove('dragging'), 120);
  }

  const output = outputs.get(hostOfWorkspace(floating.workspace) ?? '');
  const area = output?.windowsEl?.getBoundingClientRect();

  floating.x += dx;
  floating.y += dy;

  /* Leave a grabbable strip on screen. A window dragged fully off the edge
     cannot be dragged back, and there is no titlebar to alt-tab to it by. The
     far edges stop at the workspace's floating gaps, so a drag cannot take a
     window into the space the rule set aside — the same work area it was
     centred in. */
  if (area && Number.isFinite(area.width) && Number.isFinite(area.height)) {
    const gaps = floatGapsOf(floating.workspace);
    const margin = 40;
    floating.x = snapI32(Math.max(margin - floating.width,
      Math.min(floating.x, area.width - gaps.right - margin))) ?? 0;
    floating.y = snapI32(Math.max(0,
      Math.min(floating.y, area.height - gaps.bottom - margin))) ?? 0;
  } else {
    floating.x = snapI32(floating.x) ?? 0;
    floating.y = snapI32(floating.y) ?? 0;
  }

  gestureRelayout();
}

function addView({ id, title, app_id, tag, output: outputName, min_width, min_height,
    floating, minimized = false, parent, ancestors, width, height, replay,
    xwayland = false, content = 'none' }) {
  /* view.added is replayed on load and on view.query, so the same view
   * legitimately arrives more than once. */
  if (views.has(id)) return;
  vpdbg('add-arrive', { id, app: app_id, floating, xwayland, parent,
    w: width, h: height, replay: Boolean(replay) });

  /* The shell's active output decides, not the compositor's hint: focus may
   * have moved by keyboard since. The hint is only a fallback for the first
   * window, before any output is active. */
  const name = outputs.has(activeOutputName())
    ? activeOutputName()
    : (outputs.has(outputName) ? outputName : firstOutputName());
  const output = outputs.get(name);
  if (!output) return; // no outputs yet; the replay covers us

  const fragment = windowTemplate.content.cloneNode(true);
  const el = fragment.querySelector('.window');
  const viewport = fragment.querySelector('.viewport');

  el.dataset.viewId = String(id);
  viewport.dataset.viewId = String(id);
  el.addEventListener('mousedown', (event) => {
    if (!selectedIds.has(id)) clearSelection();
    if (overviewActive) {
      beginOverviewDrag(event, id);
      return;
    }
    send({ type: 'view.focus', id });
  });

  /* A client's own minimum, enforced by flexbox. Without it a divider drag
   * happily shrinks the hole past what the client accepts: the client keeps
   * its real size, the frame does not, and the window overflows its slot. */
  const safeMinWidth = Number.isFinite(min_width) && min_width > 0 ? min_width : 0;
  const safeMinHeight = Number.isFinite(min_height) && min_height > 0 ? min_height : 0;
  if (safeMinWidth > 0) el.style.minWidth = `${safeMinWidth}px`;
  if (safeMinHeight > 0) el.style.minHeight = `${safeMinHeight}px`;

  const openingWorkspace = replay ? null : output.workspace;
  views.set(id, {
    el, viewport, title, app_id, tag: tag ?? null, box: null,
    /* X11 under Xwayland, and what the client says it is showing. Only a rule
       can read either; see ruleFor. */
    xwayland: Boolean(xwayland),
    content: content || 'none',
    naturalWidth: Number.isFinite(width) && width > 0 ? width : 0,
    naturalHeight: Number.isFinite(height) && height > 0 ? height : 0,
    /* What the client says it will not go below, kept as numbers as well as on
       the element. The element carries them so flexbox enforces them, which is
       right where the layout is CSS — and useless where it is arithmetic: a
       layout that draws a window *scaled* needs the minimum scaled with it, and
       one that computes a rectangle needs to clamp before it writes it rather
       than discover afterwards that the browser refused. See canvas.js. */
    minWidth: safeMinWidth,
    minHeight: safeMinHeight,
    /* The window this one is a dialog *of*, when the compositor could name it.
       Only a layout that places windows by hand has any use for it — a dialog
       belongs beside the window it came from, and the middle of the screen is
       the middle of nothing in particular when the parent is elsewhere. */
    parent: Number.isFinite(parent) ? parent : null,
    /* Rect while floating, null while tiled; see floatingOf(). */
    floating: null,
    special: null,
    specialOutput: null,
    specialHidden: false,
    minimized: Boolean(minimized),
    /* The frame last reported to the compositor, so an unchanged one is not
       re-sent. Null for a tiled window, which needs none. */
    frame: null,
    /* Whether the compositor has been told this window floats, which is what
       keeps it stacked over the tiled ones. Separate from `floating` above:
       that is the rect, this is what went out on the wire. */
    reportedFloating: false,
    /* Set while the overview is up; see clearOverviewState(). */
    overview: null,
    pseudotile: null,
    swallow: false,
    swallowParent: null,
    swallowChild: null,
    swallowLeaf: null,
    swallowWorkspace: null,
    openingWorkspace,
    ruleSignature: null,
    ruleCapture: null,
    ruleOpacity: null,
  });
  syncWindowTitle(views.get(id));
  resizeObserver.observe(viewport);

  /* The matrix layout's history, before the window is placed anywhere: it is
     ordered by focus rather than by the tree, so a new window is at the top of
     it whichever of the paths below ends up inserting this one.
     A replayed window is not new — it is a restart's worth of windows arriving
     at once — so it is left out and takes tree order until something focuses
     it, rather than the replay's arrival order deciding the whole column. */
  if (!replay) matrixOpened(id);

  /* A rule can send the window somewhere else entirely, float it, or set the
     width of the column it opens in. Applied before anything is inserted, so
     the window goes straight where it belongs rather than appearing in one
     place and jumping to another. */
  const rule = ruleFor(app_id, title, tag, openingWorkspace,
    { xwayland: Boolean(xwayland), modal: Boolean(parent) && floating, content,
      group: false });
  const view = views.get(id);
  /* Hyprland's `animation` rule effect: this window opens and closes without
     the fade every other one gets. Kept on the view because fadeIn is also
     called on the way back from the overview and from a workspace switch. */
  view.noAnimation = rule?.animation === false;
  /* Hyprland's `keep_aspect_ratio`: the window keeps its width-to-height
     ratio when resized by hand. Read by the floating resize path, which is
     where a resize changes a window's own rectangle rather than a share of
     a container. */
  view.keepAspectRatio = rule?.keep_aspect_ratio === true;
  /* Hyprland's `minsize` / `maxsize`, as numbers. They are the window's own
     floor and ceiling, laid over whatever the client asked for; zero or
     absent leaves the client's answer. */
  const ruleMinWidth = Number.isFinite(rule?.min_width) ? rule.min_width : 0;
  const ruleMinHeight = Number.isFinite(rule?.min_height) ? rule.min_height : 0;
  if (ruleMinWidth > 0) view.minWidth = Math.max(view.minWidth, ruleMinWidth);
  if (ruleMinHeight > 0) view.minHeight = Math.max(view.minHeight, ruleMinHeight);
  view.maxWidth = Number.isFinite(rule?.max_width) && rule.max_width > 0
    ? rule.max_width : 0;
  view.maxHeight = Number.isFinite(rule?.max_height) && rule.max_height > 0
    ? rule.max_height : 0;
  if (view.minWidth > 0) el.style.minWidth = `${view.minWidth}px`;
  if (view.minHeight > 0) el.style.minHeight = `${view.minHeight}px`;
  if (view.maxWidth > 0) el.style.maxWidth = `${view.maxWidth}px`;
  if (view.maxHeight > 0) el.style.maxHeight = `${view.maxHeight}px`;
  /* Replay must resolve permission too: compositor state survives a shell
   * reload, including an old denial whose rule may just have been removed. */
  view.ruleCapture = typeof rule?.capture === 'boolean' ? rule.capture : true;
  send({ type: 'view.capture', id, capture: view.ruleCapture });
  /* Hyprland's `tearing`, `blur` and `idle_inhibit` rule effects. All are
     current policy, resolved whenever a rule matches, the same as capture. */
  view.ruleTearing = rule?.tearing === true;
  view.ruleBlur = rule?.blur === true;
  view.ruleIdleInhibit = rule?.idle_inhibit === true;
  view.ruleConfinePointer = rule?.confine_pointer === true;
  view.ruleDecorate = typeof rule?.decorate === 'boolean' ? rule.decorate : null;
  send({ type: 'view.tearing', id, tearing: view.ruleTearing });
  send({ type: 'view.blur', id, blur: view.ruleBlur });
  send({ type: 'view.idle_inhibit', id, inhibit: view.ruleIdleInhibit });
  send({ type: 'view.confine_pointer', id, confine: view.ruleConfinePointer });
  /* And `decorate`: null hands the decision back to the global policy, so a
     rule that stopped matching takes its override with it. */
  send({ type: 'view.decorations', id, decorate: view.ruleDecorate });
  const ruleOpacity = Number.isFinite(rule?.opacity) && rule.opacity >= 0
    ? rule.opacity : 1;
  view.ruleOpacity = ruleOpacity;
  send({ type: 'view.opacity_rule', id, opacity: ruleOpacity });
  view.ruleSignature = JSON.stringify(rule ?? null);
  view.swallow = rule?.swallow === true;
  if (rule?.pseudotile === true) {
    view.pseudotile = preferredPseudoDimensions(view, rule);
  }
  const target = rule && Number.isFinite(rule.workspace)
    ? rule.workspace : output.workspace;
  /* A named special from `special:NAME`, the historical bare `scratchpad`, or
     a pinned window. `pinned` is not a special in the toggling sense — it is
     visible on its output — so it is kept as its own name. */
  const special = specialName(rule) ?? (rule?.pinned === true ? 'pinned' : null);

  /* A window you just opened should be the one you are typing into, however it
     was started — a keybinding, a launcher, a link handler. The exceptions are
     narrow: a replayed window is not new, and a rule that deliberately put this
     one on another workspace was an instruction to leave it there, not to be
     taken there. */
  const focusIt = () => {
    /* A pinned window is on screen like any other and is worth focusing; a
       hidden special is not. Hyprland's `focus` rule effect can refuse the
       focus outright, which is how a launcher or a picture-in-picture window
       opens without stealing the keyboard. */
    if (!replay && !view.minimized && rule?.focus !== false
        && (special === null || special === 'pinned')
        && target === output.workspace) {
      /* Taken here rather than waited for. The compositor answers
       `view.focus` with a `view.focused` event and that echo is what normally
       moves `focusedId` — but the layout pass below runs before the echo can
       come back, and the scrolling strip scrolls to wherever `focusedId`
       points *while it renders*. Left to the echo, the first layout places a
       new window as if the old one still had focus: a column at the end of
       the strip, most of it off screen — the signing window that opened as a
       ten-pixel sliver at the edge of the monitor until Mod4 relaid it out.
       The echo still arrives and still corrects the rest of the state; this
       only makes the first placement the right one. */
      focusedId = id;
      send({ type: 'view.focus', id });
    }
  };

  if (special || (rule && rule.floating)) {
    const view = views.get(id);
    view.special = special;
    view.specialOutput = name;
    /* A named special starts hidden, like the scratchpad: it is a space you
       toggle onto the screen, not one it opens on. A pinned window is the
       exception, which is the whole of what pinned means. */
    view.specialHidden = special !== null && special !== 'pinned';
    insertLeaf(target, id);
    setFloating(id, true,
      Number.isFinite(rule.width) && rule.width > 0
        && Number.isFinite(rule.height) && rule.height > 0
        ? {
          x: Number.isFinite(rule.x) ? rule.x : 0,
          y: Number.isFinite(rule.y) ? rule.y : 0,
          width: rule.width,
          height: rule.height,
        }
        : null);
    fadeIn(id);
    focusIt();
    saveSession();
    vpdbg('add', { id, path: 'rule-float-or-special', ws: target });
    return;
  }

  /* A window that was floating comes back floating, at the rect it had —
     including one the compositor would not have floated on its own, because
     the decision to float it was the user's and is worth keeping. */
  const floatSlot = claimFloatSlot(id, app_id || title || tag, tag);
  if (floatSlot) {
    const view = views.get(id);
    view.pseudotile = floatSlot.pseudotile ?? view.pseudotile;
    view.special = floatSlot.special ?? null;
    view.specialOutput = outputs.has(floatSlot.output) ? floatSlot.output : name;
    view.specialHidden = view.special && view.special !== 'pinned'
      ? floatSlot.hidden !== false : false;
    insertLeaf(floatSlot.workspace, id);
    setFloating(id, true, floatSlot);
    fadeIn(id);
    focusIt();
    saveSession();
    vpdbg('add', { id, path: 'float-slot', ws: floatSlot.workspace });
    return;
  }

  /* If this application left a slot in the tree, it goes back into it. */
  if (!floating && claimSlot(id, app_id || title || tag, tag)) {
    treeGeneration++;
    focusIt();
    relayoutAll();
    fadeIn(id);
    saveSession();
    vpdbg('add', { id, path: 'claim-slot', ws: target });
    return;
  }


  if (trySwallow(id, ancestors, rule, floating, target)) {
    treeGeneration++;
    focusIt();
    relayoutAll();
    fadeIn(id);
    saveSession();
    vpdbg('add', { id, path: 'swallow', ws: target });
    return;
  }

  insertLeaf(target, id);

  if (rule && rule.pseudotile !== true && Number.isFinite(rule.width)
      && layoutModeOf(target) === 'scrolling') {
    /* In the strip a rule's width is the column's share of the screen, which
       is the only width a tiled window has there. */
    const found = findLeaf(id);
    const column = found
      ? workspaceRoot(target).children[columnIndexOf(target, id)] : null;
    if (column) column.width = Math.max(0.1, Math.min(rule.width, 1));
  }

  /* The compositor decides this from what the client says about itself — a
     parent toplevel, an X11 dialog type, a fixed size. Applied after the leaf
     is inserted so setFloating has a workspace to read. */
  if (floating) {
    setFloating(id, true);
    fadeIn(id);
    focusIt();
    saveSession();
    vpdbg('add', { id, path: 'client-float', ws: target });
    return;
  }

  treeGeneration++;
  focusIt();
  relayoutAll();
  fadeIn(id);
  saveSession();
  vpdbg('add', { id, path: 'tiled', ws: target });
}

/* Existing windows keep manual state when a rule stops matching. A newly
 * resolved rule applies only actions it explicitly names; this makes title and
 * tag rules useful without a config reload unexpectedly tiling or moving every
 * window whose old rule was removed. Capture is the exception: it is a current
 * permission and always resolves back to allowed when no boolean rule denies it. */
function reapplyWindowRule(id) {
  const view = views.get(id);
  if (!view) return;
  const rule = ruleFor(view.app_id, view.title, view.tag, view.openingWorkspace,
    { xwayland: view.xwayland, modal: view.parent != null && isFloating(id),
      content: view.content, group: isGroup(findLeaf(id)?.parent) });
  const capture = typeof rule?.capture === 'boolean' ? rule.capture : true;
  if (view.ruleCapture !== capture) {
    view.ruleCapture = capture;
    send({ type: 'view.capture', id, capture });
  }
  const opacity = Number.isFinite(rule?.opacity) && rule.opacity >= 0
    ? rule.opacity : 1;
  if (view.ruleOpacity !== opacity) {
    view.ruleOpacity = opacity;
    send({ type: 'view.opacity_rule', id, opacity });
  }
  /* Deduplicate compositor-side boolean/decorate effects across no-op
     title/tag reapplications so a title churn storm stays quiet. */
  const tearing = rule?.tearing === true;
  if (view.ruleTearing !== tearing) {
    view.ruleTearing = tearing;
    send({ type: 'view.tearing', id, tearing });
  }
  const blur = rule?.blur === true;
  if (view.ruleBlur !== blur) {
    view.ruleBlur = blur;
    send({ type: 'view.blur', id, blur });
  }
  const idleInhibit = rule?.idle_inhibit === true;
  if (view.ruleIdleInhibit !== idleInhibit) {
    view.ruleIdleInhibit = idleInhibit;
    send({ type: 'view.idle_inhibit', id, inhibit: idleInhibit });
  }
  const confinePointer = rule?.confine_pointer === true;
  if (view.ruleConfinePointer !== confinePointer) {
    view.ruleConfinePointer = confinePointer;
    send({ type: 'view.confine_pointer', id, confine: confinePointer });
  }
  const decorate = typeof rule?.decorate === 'boolean' ? rule.decorate : null;
  if (view.ruleDecorate !== decorate) {
    view.ruleDecorate = decorate;
    send({ type: 'view.decorations', id, decorate });
  }

  const signature = JSON.stringify(rule ?? null);
  if (signature === view.ruleSignature) return;
  view.ruleSignature = signature;
  if (!rule) return;

  let changed = false;
  const target = validWorkspaceId(rule.workspace)
    ? ensureWorkspace(rule.workspace) : null;
  if (target !== null) changed = moveViewToWorkspace(id, target) || changed;

  const special = specialName(rule);
  if (special !== null) {
    if (view.special !== special) {
      view.special = special;
      view.specialOutput = hostOfWorkspace(workspaceOf(id)) ?? activeOutputName();
      view.specialHidden = true;
      if (!isFloating(id)) setFloating(id, true);
      changed = true;
    }
  } else if (rule.pinned === true && view.special !== 'pinned') {
    view.special = 'pinned';
    view.specialOutput = hostOfWorkspace(workspaceOf(id)) ?? activeOutputName();
    view.specialHidden = false;
    if (!isFloating(id)) setFloating(id, true);
    changed = true;
  } else if (rule.floating === true && !isFloating(id)) {
    setFloating(id, true,
      Number.isFinite(rule.width) && rule.width > 0
        && Number.isFinite(rule.height) && rule.height > 0
        ? {
          x: Number.isFinite(rule.x) ? rule.x : 0,
          y: Number.isFinite(rule.y) ? rule.y : 0,
          width: rule.width,
          height: rule.height,
        }
        : null);
    changed = true;
  }

  if (rule.pseudotile === true) {
    const dimensions = preferredPseudoDimensions(view, rule);
    if (view.pseudotile?.width !== dimensions.width
        || view.pseudotile?.height !== dimensions.height) {
      view.pseudotile = dimensions;
      changed = true;
    }
  }
  if (typeof rule.swallow === 'boolean') view.swallow = rule.swallow;
  view.keepAspectRatio = rule?.keep_aspect_ratio === true;

  const workspace = workspaceOf(id);
  if (!isFloating(id) && rule.pseudotile !== true
      && Number.isFinite(rule.width) && workspace !== null
      && layoutModeOf(workspace) === 'scrolling') {
    const root = workspaceRoot(workspace);
    const column = root.children[columnIndexOf(workspace, id)];
    const width = Math.max(0.1, Math.min(rule.width, 1));
    if (column && column.width !== width) {
      column.width = width;
      changed = true;
    }
  }

  if (isFloating(id) && Number.isFinite(rule.width) && rule.width > 0
      && Number.isFinite(rule.height) && rule.height > 0) {
    const floating = floatingOf(id);
    floating.x = Number.isFinite(rule.x) ? rule.x : floating.x;
    floating.y = Number.isFinite(rule.y) ? rule.y : floating.y;
    floating.width = rule.width;
    floating.height = rule.height;
    changed = true;
  }
  if (changed) {
    treeGeneration++;
    relayoutAll();
    saveSession();
  }
}

function reapplyWindowRules() {
  for (const id of views.keys()) reapplyWindowRule(id);
}

function setSpecial(id, special, hide = false) {
  const view = views.get(id);
  const outputName = activeOutputName();
  const output = outputs.get(outputName);
  if (!view || !output) return false;

  view.special = special;
  view.specialOutput = outputName;
  /* `pinned` is never hidden; every other special is hidden when `hide` says
     so, which is how it is moved to and then toggled onto the screen. */
  view.specialHidden = special !== 'pinned' && hide;
  if (!isFloating(id)) setFloating(id, true);
  view.floating.workspace = output.workspace;
  relayoutAll();
  saveSession();
  return true;
}

function toggleSpecial(name, tag = null) {
  const candidates = [...specialEntries()].filter(([, , view]) =>
    view.special === name && (!tag || view.tag === tag));
  const entry = candidates.find(([, , view]) => !view.specialHidden)
    ?? candidates[0];
  if (!entry) return;
  const [id, floating, view] = entry;
  if (!view.specialHidden) {
    view.specialHidden = true;
    relayoutAll();
    focusFirstOn(activeOutputName());
  } else {
    const outputName = activeOutputName();
    const output = outputs.get(outputName);
    if (!output) return;
    view.specialOutput = outputName;
    view.specialHidden = false;
    floating.workspace = output.workspace;
    relayoutAll();
    send({ type: 'view.focus', id });
  }
  saveSession();
}

function moveToSpecial(name) {
  if (focusedId == null) return;
  if (setSpecial(focusedId, name, true)) focusFirstOn(activeOutputName());
}

function togglePinned() {
  if (focusedId == null) return;
  const view = views.get(focusedId);
  if (!view) return;
  if (view.special === 'pinned') {
    view.special = null;
    view.specialHidden = false;
    const output = outputs.get(view.specialOutput ?? activeOutputName());
    if (output && view.floating) view.floating.workspace = output.workspace;
    view.specialOutput = null;
    relayoutAll();
    saveSession();
  } else {
    setSpecial(focusedId, 'pinned');
  }
}

/* The first window inside a subtree, in tree order. */
function firstLeafIn(node) {
  if (node.type === 'leaf') return views.has(node.id) ? node.id : null;
  for (const [leaf] of walk(node)) {
    if (views.has(leaf.id)) return leaf.id;
  }
  return null;
}

/* Which window to focus once this one closes.
 *
 * Picked before the window is removed, because afterwards the tree has already
 * collapsed around the hole and there is nothing left to say where it was.
 *
 * The two layouts want different answers. In the strip, closing a window should
 * leave you on the column to its left — the strip has a direction, and being
 * dropped at its start after closing something in the middle means scrolling
 * back. In a tiling tree the meaningful neighbour is the one it shared a
 * container with, which is what "the parent" amounts to: the split it was part
 * of, not whatever happens to be first on the workspace. */
function focusAfterClosing(id) {
  const workspace = workspaceOf(id);
  if (workspace === null) return null;

  const found = findLeaf(id);

  if (layoutModeOf(workspace) === 'scrolling' && found) {
    const root = workspaceRoot(workspace);
    const index = columnIndexOf(workspace, id);
    const column = root.children[index];

    /* Another window stacked in the same column comes first: closing one of a
       pair should not move you to a different column. */
    if (column && column.type === 'split') {
      const leaves = [...walk(column)].map(([leaf]) => leaf)
        .filter((leaf) => leaf.id !== id && views.has(leaf.id));
      if (leaves.length > 0) return leaves[0].id;
    }

    /* Then the column to the left, and only if there is none, the right. */
    for (const next of [index - 1, index + 1]) {
      const neighbour = root.children[next];
      const pick = neighbour ? firstLeafIn(neighbour) : null;
      if (pick !== null && pick !== id) return pick;
    }
  }

  if (found) {
    const siblings = found.parent.children;
    const at = siblings.indexOf(found.leaf);
    for (const next of [at - 1, at + 1]) {
      const sibling = siblings[next];
      const pick = sibling ? firstLeafIn(sibling) : null;
      if (pick !== null && pick !== id) return pick;
    }
  }

  /* Nothing beside it — a floating window, or the last one in its container.
     Anything still on the workspace beats dropping focus to the shell. */
  const remaining = idsOf(workspace).filter((other) => other !== id);
  return remaining.length > 0 ? remaining[0] : null;
}

function removeView(id) {
  const view = views.get(id);
  if (!view) return;

  const wasFocused = focusedId === id;
  const workspace = workspaceOf(id);
  vpdbg('remove', { id, wasFocused, ws: workspace });
  /* Worked out while the tree still knows where this window was. */
  let successor = wasFocused ? focusAfterClosing(id) : null;
  let restoredSwallow = false;

  if (view.swallowParent != null) {
    const parentId = view.swallowParent;
    const parent = views.get(parentId);
    const current = findLeaf(id)?.leaf;
    if (parent) {
      parent.swallowChild = null;
      if (current) {
        current.id = parentId;
        restoredSwallow = true;
      } else if ((view.swallowWorkspace ?? parent.swallowWorkspace) != null) {
        workspaceRoot(view.swallowWorkspace ?? parent.swallowWorkspace)
          .children.push(newLeaf(parentId));
        restoredSwallow = true;
      }
      parent.swallowWorkspace = null;
      if (wasFocused) successor = parentId;
    }
    view.swallowParent = null;
    view.swallowLeaf = null;
    view.swallowWorkspace = null;
  } else if (view.swallowChild != null) {
    const childId = view.swallowChild;
    const child = views.get(childId);
    if (child) {
      child.swallowParent = null;
      child.swallowLeaf = null;
      child.swallowWorkspace = null;
    }
    view.swallowChild = null;
    view.swallowWorkspace = null;
    if (wasFocused && child) successor = childId;
  }

  if (view.dragTimer !== undefined && view.dragTimer !== null) {
    clearTimeout(view.dragTimer);
    view.dragTimer = null;
  }
  if (draggedWindowId === id) draggedWindowId = null;
  selectedIds.delete(id);
  view.entranceTween = false;
  view.entrance = null;
  view.entranceToken = (view.entranceToken ?? 0) + 1;

  resizeObserver.unobserve(view.viewport);
  view.el.remove();
  /* The floating rect and the overview state live on the record, so they go
     with it — there is no second structure left to forget. Clear any stale
     parent references pointing at the removed view. */
  views.delete(id);
  for (const other of views.values()) {
    if (other.parent === id) other.parent = null;
  }
  if (!restoredSwallow) removeLeaf(id);
  /* Which window is a workspace's sun is one of the few things kept outside
     the record, because it is a property of the workspace rather than of the
     window — so it does have to be forgotten by hand. */
  solarForget(id);
  /* And the focus history the matrix layout lays itself out from, for the
     same reason: it is state about a window kept outside the record. A stale
     id there would hold a slot for a window that no longer exists. */
  matrixClosed(id);
  /* And where it sat on the canvas's plane, which is kept outside the record
     for the same reason again. A stale place there is a rectangle nothing
     draws — until fit-to-all measures the bounding box it is part of and fits
     the view around a window that is gone. */
  canvasClosed(id);
  treeGeneration++;
  /* By id, not by the workspace this window was on a moment ago: the claim is
     what the bar and the notification popups read, and one left behind under a
     stale key keeps them hidden for a window that is gone. Sweep maximized
     entries by value on the same basis. */
  forgetFullscreen(id);
  forgetMaximized(id);

  relayoutAll();
  /* A closed window means one fewer slot to restore next time. */
  saveSession();

  /* Keep something focused on the workspace the window left behind. Closing
   * with Mod4+Shift+q, or a terminal exiting on Ctrl-D, would otherwise drop
   * focus to the shell and leave the keyboard pointing at nothing. */
  if (wasFocused) {
    focusedId = null;
    send(successor !== null
      ? { type: 'view.focus', id: successor }
      : { type: 'shell.focus' });
  }
}

function setFullscreen(id, on) {
  dissolveSwallow(id);
  const workspace = workspaceOf(id);
  if (workspace === null) {
    /* Nothing to lay out, but a claim on this window is still a claim, and
       leaving it recorded is what keeps an output silent for a fullscreen
       window this shell can no longer place. */
    if (!on && forgetFullscreen(id)) relayoutAll();
    return;
  }

  /* Only this workspace's fullscreen window is displaced. Whatever the other
     monitor is showing is none of its business. */
  const previous = fullscreenOn(workspace);
  if (on) {
    fullscreens.set(workspace, id);
  } else {
    /* By id, and so wherever it was recorded: this window may have gone
       fullscreen on one workspace and left it from another, and a claim left
       on the first keeps hiding that screen's bar and its notifications. */
    forgetFullscreen(id);
  }
  const current = fullscreenOn(workspace);

  /* The client has to be told, not just resized: applications rearrange their
   * own layout on the fullscreen state rather than on size alone. */
  if (previous !== null && previous !== current) {
    send({ type: 'view.fullscreen', id: previous, fullscreen: false });
  }
  if (current !== null && current !== previous) {
    send({ type: 'view.fullscreen', id: current, fullscreen: true });
  }
  if (on) cancelFlip(id, false);
  relayoutAll();
  if (on) reportGeometry(id);
}

function toggleFullscreen() {
  if (focusedId == null) return;
  setFullscreen(focusedId, !isFullscreen(focusedId));
}

function forgetMaximized(id) {
  let cleared = false;
  for (const [ws, maxId] of maximized) {
    if (maxId === id) {
      maximized.delete(ws);
      cleared = true;
    }
  }
  return cleared;
}

function setMaximized(id, on, notifyClient = true) {
  if (!views.has(id)) return;
  const workspace = workspaceOf(id);
  if (workspace === null) {
    if (!on && forgetMaximized(id)) relayoutAll();
    return;
  }

  const previous = maximized.get(workspace) ?? null;
  const hasStale = !on && [...maximized.entries()]
    .some(([ws, maxId]) => ws !== workspace && maxId === id);
  if ((on && previous === id) || (!on && previous !== id && !hasStale)) {
    return;
  }

  dissolveSwallow(id);
  if (on) {
    forgetMaximized(id);
    maximized.set(workspace, id);
  } else {
    forgetMaximized(id);
  }
  const current = maximized.get(workspace) ?? null;

  /* A second maximized window displaces the first even when this transition
   * came from a client. That client already knows its own state; the displaced
   * one does not. */
  if (previous !== null && previous !== current) {
    send({ type: 'view.maximized', id: previous, maximized: false });
  }
  if (notifyClient && current !== null && current !== previous) {
    send({ type: 'view.maximized', id: current, maximized: true });
  }
  relayoutAll();
}

function toggleMaximized() {
  if (focusedId == null) return;
  setMaximized(focusedId, !isMaximized(focusedId));
}

function setMinimized(id, minimized, notifyCompositor = true) {
  const view = views.get(id);
  if (!view || view.minimized === minimized) return;
  view.minimized = minimized;
  if (notifyCompositor) {
    send({ type: 'view.minimized', id, minimized });
  }
  relayoutAll();
}

function toggleMinimized() {
  if (focusedId != null) setMinimized(focusedId, true);
}

/* Colours from the config file, as CSS custom properties.
   Names are restricted to what a custom property may contain and values to
   what a colour may: this is a string from a file being written into the
   document's style, and "it is the user's own config" is not a reason to hand
   it a wider grammar than it needs. Unknown names are allowed through — the
   stylesheet decides what it reads, and a typo showing no effect is a better
   failure than a silent whitelist that has to be edited to add a variable. */
function applyTheme(theme) {
  if (!theme || typeof theme !== 'object') return;
  const style = document.documentElement.style;
  for (const [key, value] of Object.entries(theme)) {
    if (!/^[a-z][a-z0-9-]*$/.test(key)) continue;
    if (typeof value !== 'string' || !/^[#a-zA-Z0-9(),.%\s/-]+$/.test(value)) continue;
    style.setProperty('--' + key, value);
  }
  /* A theme may carry `--border-focus`; the drift hue read from it is stale. */
  resetBorderFocusHue();
}

/* The gaps from the config file's `gaps` block — the first-class way to set
   them, in contrast to the theme keys `gap` / `gap-outer` which are lengths
   for anyone who wants a unit they choose. `inner` lands on `--gap` and
   `outer` on `--gap-outer`, which `gapPx()` / `gapOuterPx()` read back for
   the layouts, and `smart` is remembered so a lone window can drop the inner
   gap. Applied after the theme so the explicit option wins on reload; a
   `gaps` block and a theme that disagree are the user's own conflict.
   Absence leaves each field's shell default standing (inner 8, outer 0,
   smart off). */
function applyGaps(gaps) {
  if (gaps === undefined || gaps === null) return;
  const style = document.documentElement.style;
  if (gaps.inner !== null && gaps.inner !== undefined) {
    const px = Number(gaps.inner);
    if (Number.isFinite(px)) style.setProperty('--gap', px + 'px');
  }
  if (gaps.outer !== null && gaps.outer !== undefined) {
    const px = Number(gaps.outer);
    if (Number.isFinite(px)) style.setProperty('--gap-outer', px + 'px');
  }
  if (gaps.smart !== null && gaps.smart !== undefined) {
    gapsSmart = gaps.smart === true;
  }
}

function applyWorkspaceRules(rules) {
  workspaceRules.clear();
  if (!Array.isArray(rules)) return;
  /* Stored, not created. A ruled workspace is made when something switches to
     it, which is what lets its `default_name` and `on_created_empty` run at
     that moment rather than for every ruled number at load. The home is
     remembered now so the switch that creates it knows where it belongs. */
  for (const rule of rules) {
    const n = Number(rule?.workspace);
    if (!validWorkspaceId(n)) continue;
    workspaceRules.set(n, rule);
    if (typeof rule.output === 'string') workspaceHomes.set(n, rule.output);
  }
}

/* The focused border's hue drift, for an OLED panel (`border.animated`).
 *
 * A bright, saturated border held in one place while a window stays focused is
 * a static shape that ages the subpixels under it — and a saturated colour
 * grinds only one channel. The answer is not a brighter loop: it is a DIM,
 * low-saturation border whose hue keeps moving, so the load is shared across
 * the red, green and blue subpixels and no one of them carries it for hours.
 *
 * The hue is the theme's own focus hue, wandered by three sines whose periods
 * are pairwise incommensurate (47/71/113s), so the composite never loops back
 * to the same colour at the same time — the same bargain the OLED gradient
 * wallpaper strikes. Saturation is capped and lightness fixed low, so even the
 * brightest moment of the drift stays well under half drive.
 *
 * It is cheap: one custom property written five times a second, which the
 * focused border and its ring read. Nothing is redrawn per frame. */
let borderAnimated = false;
let borderDriftTimer = null;
let borderDriftStart = 0;
/* The rendered focus hue, resolved once per theme/border change rather than on
 * every 200 ms tick: getComputedStyle forces style resolution, and the only
 * thing that changes the answer is a `--border-focus` rewrite above. */
let borderFocusCache = null;

function resetBorderFocusHue() {
  borderFocusCache = null;
}

/* The theme's focus colour as hue + saturation. Read from the document so a
 * theme that names its own focus colour is followed; the fallback is the
 * shell's own blue, for a desktop that has not themed it. */
function borderFocusHue() {
  if (borderFocusCache !== null) return borderFocusCache;
  let raw = '';
  if (typeof getComputedStyle === 'function') {
    raw = getComputedStyle(document.documentElement)
      .getPropertyValue('--border-focus').trim();
  }
  let r, g, b;
  const hex = raw.match(/^#([0-9a-f]{3}|[0-9a-f]{6})$/i);
  if (hex) {
    let h = hex[1];
    if (h.length === 3) h = h.split('').map((c) => c + c).join('');
    r = parseInt(h.slice(0, 2), 16) / 255;
    g = parseInt(h.slice(2, 4), 16) / 255;
    b = parseInt(h.slice(4, 6), 16) / 255;
  } else {
    const m = raw.match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)/);
    if (m) { r = +m[1] / 255; g = +m[2] / 255; b = +m[3] / 255; }
    else {
      borderFocusCache = { h: 220, s: 0.5 };
      return borderFocusCache;
    }
  }
  const max = Math.max(r, g, b), min = Math.min(r, g, b);
  const l = (max + min) / 2, d = max - min;
  let h = 0, s = 0;
  if (d !== 0) {
    s = l > 0.5 ? d / (2 - max - min) : d / (max + min);
    if (max === r) h = (g - b) / d + (g < b ? 6 : 0);
    else if (max === g) h = (b - r) / d + 2;
    else h = (r - g) / d + 4;
    h *= 60;
  }
  borderFocusCache = { h, s };
  return borderFocusCache;
}

function tickBorderDrift() {
  const { h, s } = borderFocusHue();
  const t = (performance.now() - borderDriftStart) / 1000;
  const hue = (h + 60 * Math.sin(2 * Math.PI * t / 47)
                 + 40 * Math.sin(2 * Math.PI * t / 71)
                 + 25 * Math.sin(2 * Math.PI * t / 113) + 360) % 360;
  const sat = Math.min(s, 0.25);
  const light = 0.42;
  document.documentElement.style.setProperty('--border-focus-drift',
    `hsl(${hue.toFixed(1)}, ${(sat * 100).toFixed(1)}%, ${(light * 100).toFixed(1)}%)`);
}

function setBorderAnimated(on) {
  if (on === borderAnimated) return;
  borderAnimated = on;
  const root = document.documentElement;
  if (on) {
    root.classList.add('border-animated');
    borderDriftStart = performance.now();
    tickBorderDrift();
    borderDriftTimer = setInterval(tickBorderDrift, 200);
  } else {
    root.classList.remove('border-animated');
    if (borderDriftTimer !== null) {
      clearInterval(borderDriftTimer);
      borderDriftTimer = null;
    }
    root.style.removeProperty('--border-focus-drift');
  }
}

/* The window border from the config file's `border` block. `radius` lands on
   `--window-radius` and `width` on `--window-border`, which `.window` draws
   its corners and its edge with.

   The two properties here the compositor also reads. Everything else the
   shell is told about its own appearance it keeps to itself; these describe a
   corner that has a client surface in it, and the compositor crops that
   surface to the same corner — the outer radius less the border — so the
   values that arrive here have already been used on the other side, and
   disagreeing with them is not an option the shell has. Absence leaves each
   property as the stylesheet declares it. */
function applyBorder(border) {
  if (border === undefined || border === null) return;
  resetBorderFocusHue();
  const style = document.documentElement.style;
  if (border.radius !== null && border.radius !== undefined) {
    const px = Number(border.radius);
    if (Number.isFinite(px)) style.setProperty('--window-radius', px + 'px');
  }
  if (border.width !== null && border.width !== undefined) {
    const px = Number(border.width);
    if (Number.isFinite(px)) style.setProperty('--window-border', px + 'px');
  }
  /* Smart radius, which is not a length and so is remembered rather than set
     on a property. Absent is off: it is its own setting and does not follow
     `gaps.smart` — see `borderSmart` in scrolling.js for why that default was
     dropped — so only a value that is actually there is read. */
  if (border.smart !== null && border.smart !== undefined) {
    borderSmart = border.smart === true;
  }
  /* The OLED hue drift. Absent leaves it as it was, the same bargain the other
     border keys strike; an explicit false takes it down and stops the timer. */
  if (border.animated !== null && border.animated !== undefined) {
    setBorderAnimated(border.animated === true);
  }
}

function applyBarMode(mode) {
  const next = mode === 'hidden' || mode === 'auto' || mode === 'visible'
    ? mode : 'visible';
  if (next === barMode) return;
  barMode = next;
  /* Existing outputs keep whatever they were told individually, except that a
     mode change is exactly when that should be reconsidered: switching to
     'visible' with every output toggled off would otherwise show nothing. */
  for (const output of outputs.values()) {
    output.barHidden = barMode !== 'visible';
  }
  relayoutAll();
}

/* Whether the floating `auto` bar asks the compositor to blur the windows
   behind it. The blur is a framebuffer effect carried on the bar's overlay
   rectangle, not a CSS filter; false drops it and leaves the bar flat. Docked
   and hidden bars blur nothing regardless, so a relayout is only needed when
   the setting actually changed. */
function applyBarBlur(blur) {
  const next = blur !== false;
  if (next === barBlur) return;
  barBlur = next;
  relayoutAll();
}

function toggleBar() {
  const output = outputs.get(activeOutputName());
  if (!output) return;
  output.barHidden = !output.barHidden;
  relayoutAll();
}

function activeWorkspace() {
  if (focusedId != null) return workspaceOf(focusedId);
  const outputName = activeOutputName();
  const output = outputs.get(outputName);
  return output ? output.workspace : 1;
}

function nodeContains(node, id) {
  if (!node) return false;
  if (node.type === 'leaf') return node.id === id;
  return [...walk(node)].some(([leaf]) => leaf.id === id);
}

function focusParent() {
  const ws = activeWorkspace();

  if (layoutModeOf(ws) === 'scrolling') {
    const allIds = idsOf(ws);
    if (allIds.length === 0) return;

    const allSelected = allIds.length > 0 && allIds.every((id) => selectedIds.has(id));
    if (allSelected) {
      selectedIds.clear();
      if (focusedId != null) selectedIds.add(focusedId);
    } else {
      selectedIds.clear();
      allIds.forEach((id) => selectedIds.add(id));
    }
    relayoutAll();
    return;
  }

  if (focusedId == null) return;
  const root = workspaces.get(ws);
  if (!root) return;

  const found = findLeaf(focusedId);
  if (!found) return;

  if (selectedContainer == null || !nodeContains(selectedContainer, focusedId)) {
    selectedContainer = found.parent;
  } else {
    const parentOfContainer = findParentOf(root, selectedContainer);
    if (parentOfContainer != null) {
      selectedContainer = parentOfContainer;
    }
  }

  selectedIds.clear();
  if (selectedContainer) {
    for (const [leaf] of walk(selectedContainer)) {
      selectedIds.add(leaf.id);
    }
  }
  relayoutAll();
}
