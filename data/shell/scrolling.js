/* SPDX-License-Identifier: MIT
 *
 * The scrolling layout, and the overview.
 *
 * niri's model: an endless strip of columns that scrolls to follow focus, where
 * opening a window never resizes the ones already open. The overview lives here
 * because it is the same problem — every workspace laid out at once, scaled.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */
/* ------------------------------------------------------------------------
 * Scrolling layout (niri)
 *
 * A workspace is an endless horizontal strip of columns. Each column holds one
 * or more windows stacked vertically, and columns keep the width they were
 * given: opening a window never reflows the ones already there, it just makes
 * the strip longer. The view scrolls to keep the focused column on screen.
 *
 * The tree still holds the structure — the root's children are the columns —
 * so everything that walks or edits it keeps working. What differs is the
 * rendering: fixed widths and a scroll offset instead of flex-grow.
 * --------------------------------------------------------------------- */

/* Column widths as a fraction of the output, cycled by layout.column.width.
 * Same set as niri's default preset list. */
const COLUMN_WIDTHS = [1 / 3, 1 / 2, 2 / 3, 1];

/* Width of the divider between columns, which is --gap (the inner gap). Read
   from the stylesheet so the two cannot drift apart, with a fallback for the
   case where computed styles are unavailable (the test harness has no layout
   engine). */
function gapPx(workspace = renderingWorkspace ?? activeWorkspace()) {
  const configured = workspaceRule(workspace).gaps?.inner;
  if (Number.isFinite(configured)) return configured;
  const raw = typeof getComputedStyle === 'function'
    ? getComputedStyle(document.documentElement).getPropertyValue('--gap')
    : '';
  const value = parseInt(raw, 10);
  return Number.isFinite(value) ? value : 8;
}

/* The outer gap: extra space around the edge of the output, added *on top of*
   the inner gap. Sway's `gaps.outer`. Default 0, so without it the desktop's
   edge is just the inner gap, exactly as it has always been. */
function gapOuterPx(workspace = renderingWorkspace ?? activeWorkspace()) {
  const configured = workspaceRule(workspace).gaps?.outer;
  if (Number.isFinite(configured)) return configured;
  /* The computed value first, because a theme may set this in a stylesheet
     rather than through `gaps` — and the inline property after it, which is
     where applyGaps() writes and the only one a shell running without a
     browser (tests/shell.test.js) has. */
  const raw = (typeof getComputedStyle === 'function'
    ? getComputedStyle(document.documentElement).getPropertyValue('--gap-outer')
    : '') || document.documentElement.style.getPropertyValue('--gap-outer');
  const value = parseInt(raw, 10);
  return Number.isFinite(value) ? value : 0;
}

/* Whether smart gaps drop the inner gap for a lone window. */
let gapsSmart = false;

/* Whether smart radius squares that same window's corners, and null for "not
   said".

   Null means off. It used to follow `gaps.smart`, on the argument that smart
   gaps push a lone window against the edge of the screen and a rounded corner
   there is a notch of wallpaper in the corner of the monitor. That argument is
   still true and it is still not worth what it cost: a radius that was asked
   for went unhonoured on every desktop with one window on it, which reads as
   the setting being broken rather than as a rule being applied — and it comes
   back the moment a second window opens, which reads as nothing at all.
   Somebody who wants sway's behaviour asks for it with `border.smart`. */
let borderSmart = null;

/* Whether a lone window is drawn square. See `borderSmart`.
 *
 * Following the gaps means following the *reason* for them, not the setting:
 * smart gaps square a lone window because they push it against the edge of the
 * screen, where a rounded corner is a notch of wallpaper in the corner of the
 * monitor. An outer gap keeps it off that edge — the window is inset from the
 * screen on every side and its corners are over the desktop, where a curve is
 * simply a curve — so there is nothing there to square it for.
 *
 * Set on its own, `border.smart` is taken at its word either way: someone who
 * asked for square corners is not asking about gaps. */
function smartRadius() {
  return borderSmart === true;
}

/* True when the workspace shows a single window that fills the tiling area —
   the condition under which smart gaps collapse to the outer gap only.

   Filling it is half the condition, not an afterthought. In the strip a column
   keeps the width it was given, so a lone half-width column does not reach its
   own screen edge no matter what the padding is: dropping the edge gap there
   only makes the column a little wider and slides it, which is not what smart
   gaps are for. Every other layout gives a single window the whole area, so
   there the count alone settles it. */
function singleWindowOn(workspace) {
  if (workspace == null) return false;
  if (leavesOf(workspace)
    .filter((leaf) => views.has(leaf.id) && !isMinimized(leaf.id)).length !== 1) {
    return false;
  }
  if (layoutModeOf(workspace) !== 'scrolling') return true;

  /* Same filter renderStrip uses: a child with no view of its own is a slot
     nothing has claimed yet and is not drawn, so it is not a column. */
  const columns = (workspaces.get(workspace)?.children ?? []).filter(hasLayoutView);
  return columns.length === 1 && (columns[0].width ?? 0) >= 1;
}

/* The effective padding around the edge of this workspace's tiling area. It
   is inner + outer normally; with smart gaps and a single window it is just
   the outer gap, so a lone window does not sit far from its own screen edge. */
function edgeGapPx(workspace) {
  const smart = workspaceRule(workspace).gaps?.smart ?? gapsSmart;
  if (smart && singleWindowOn(workspace)) return Math.max(0, gapOuterPx(workspace));
  return Math.max(0, gapPx(workspace) + gapOuterPx(workspace));
}

const COLUMN_HEIGHTS = [1 / 3, 1 / 2, 2 / 3, 1];

/* `area` may be supplied by the caller. The overview renders a strip into a
 * container that is not in the document yet, and an unattached element measures
 * zero — which collapsed every column to nothing and left the windows sized by
 * their own content instead of by the layout. */
function renderStrip(root, output, area = null) {
  const strip = document.createElement('div');
  strip.className = 'strip';

  if (area === null) {
    /* The measured rect is the border box, and `.windows` is padded by the
       edge gap (inner + outer) on every side. Sizing columns against it makes
       a full-width column two gaps wider than the space it can actually occupy
       — it overflowed the right edge and never sat centred. The strip lives
       inside the padding, so that is what it has to be measured against. */
    const rect = output.windowsEl.getBoundingClientRect();
    if (!rect || !Number.isFinite(rect.width) || !Number.isFinite(rect.height)) {
      return strip;
    }
    const pad = edgeGapPx(output.workspace);
    area = { width: rect.width - pad * 2, height: rect.height - pad * 2 };
  }
  if (!Number.isFinite(area.width) || !Number.isFinite(area.height)) {
    return strip;
  }
  const columns = root.children.filter(hasLayoutView);

  let offset = 0;
  let focusedStart = null;
  let focusedWidth = 0;

  /* Each column is its share of the width once a divider gap is added
     back: (area + gap) * weight - gap. A full-width column therefore
     gets the whole area, fractions summing to 1 (two halves, thirds)
     fill it exactly divider included, and a column's width depends on
     its own weight alone — opening another column never resizes the
     ones already there, which spreading the dividers over the column
     count (as this used to) did, and shrank even a full-width column
     below the area so its parked neighbour started inside the output. */
  const innerGap = Math.max(0, gapPx(output.workspace));

  columns.forEach((column, i) => {
    const colWeight = Number.isFinite(column.width) && column.width > 0
      ? column.width : 1 / 2;
    const width = Math.max(1,
      Math.round((area.width + innerGap) * colWeight - innerGap));

    if (i > 0) {
      /* Grabbable edge, same as between tiled windows. It drags the column to
         its left; the gap it sits in is shell-drawn, so no compositor support
         is needed. */
      const divider = document.createElement('div');
      divider.className = 'divider';
      divider.addEventListener('mousedown', (event) =>
        beginColumnDrag(event, output.workspace, columns[i - 1]));
      strip.append(divider);
      /* Counted, or the scroll offset drifts by one gap per column and the
         focused column stops lining up with the edge of the screen. */
      offset += innerGap;
    }

    const el = document.createElement('div');
    el.className = 'column';
    el.style.width = `${width}px`;

    /* A column is itself a vertical stack, so the existing renderer handles
       what is inside it. */
    const inner = renderTree(column);
    if (inner) el.append(inner);
    strip.append(el);

    if (containsFocus(column)) {
      focusedStart = offset;
      focusedWidth = width;
    }
    offset += width;
  });

  /* Scroll the least amount that brings the focused column fully into view. A
     column wider than the screen is aligned to the left edge instead, since it
     cannot be fully shown either way. Suppressed mid-gesture: the fingers are
     driving, and snapping back to the focused column would fight them. */
  const dragging = gestureWorkspace === output.workspace
    || columnDragWorkspace === output.workspace;
  const workspace = output.workspace;
  const lastScroll = scrollOffsets.get(workspace) ?? 0;
  let scroll = lastScroll;
  if (focusedStart !== null && !dragging) {
    if (focusedWidth >= area.width || focusedStart < scroll) {
      scroll = focusedStart;
    } else if (focusedStart + focusedWidth > scroll + area.width) {
      scroll = focusedStart + focusedWidth - area.width;
    }
  }
  /* Never scroll past either end of the strip. */
  scroll = Math.max(0, Math.min(scroll, Math.max(0, offset - area.width)));
  /* Whether this workspace already had an offset, read before the map is
     written below: after `set` the answer is always yes and the strip
     animates in from zero instead of appearing where it belongs. Only record
     the new offset when the container actually has width — a hidden or
     zero-sized pass (such as custom CSS hiding `.windows` while locked) would
     otherwise clamp the saved scroll position back to zero. */
  const hadOffset = scrollOffsets.has(workspace);
  if (area.width > 0) scrollOffsets.set(workspace, scroll);

  /* The strip element is new every render, so it would simply appear already
     scrolled. Start it where the last one ended and move it in the same frame
     the windows are flipped, so the two animations run together. A workspace
     being drawn for the first time has no last one, so it starts at its final
     offset rather than sliding in from the left. */
  const previous = hadOffset ? lastScroll : scroll;
  strip.style.transform = `translateX(${-(dragging ? scroll : previous)}px)`;
  strip.dataset.scroll = String(scroll);
  if (dragging) strip.classList.add('dragging');

  vpdbg('strip', {
    ws: workspace,
    cols: columns.map((c) => ({ w: c.width ?? null, ids: [...walk(c)].map(([l]) => l.id) })),
    area: [Math.round(area.width), Math.round(area.height)],
    fStart: focusedStart, fWidth: focusedWidth,
    last: lastScroll, scroll, prev: previous, drag: dragging,
  });
  return columns.length > 0 ? strip : null;
}

/* Reshape existing workspaces when the layout model changes at runtime.
 *
 * The two models share the tree but read it differently: the strip needs the
 * root to be horizontal with one child per column, and each column to carry a
 * width. Coming back the other way, those widths are meaningless and the tabbed
 * containers a strip never has are left alone. Without this a switch mid-session
 * renders a tree the new model cannot make sense of. */
function normaliseForLayout(workspace = null) {
  for (const [n, root] of workspaces) {
    if (workspace !== null && workspace !== n) continue;
    if (layoutModeOf(n) === 'scrolling') {
      root.dir = 'horizontal';
      root.layout = 'split';
      for (const column of root.children) {
        if (column.width === undefined) column.width = COLUMN_WIDTHS[1];
        if (column.type === 'split') column.dir = 'vertical';
      }
    } else {
      for (const column of root.children) delete column.width;
    }
  }
  if (workspace !== null) {
    scrollOffsets.delete(workspace);
  } else {
    scrollOffsets.clear();
  }
}

/* Every workspace at once, laid out as a grid of miniature desktops.
 *
 * Each thumbnail renders the workspace's real tree — the same renderTree and
 * renderStrip used for the live layout — inside a container sized to the output
 * and then scaled down. That is what makes the miniatures accurate rather than
 * an approximation of the layout: they *are* the layout, drawn smaller.
 *
 * The windows inside are real surfaces. The compositor shrinks them for us,
 * told through the scale on view.layout, so nothing is asked to resize. */
/* Which workspaces each output shows in the overview.
 *
 * A window element exists once in the DOM, so a workspace can only be drawn on
 * one screen — rendering every workspace on every output would have each grid
 * steal the windows from the last. Dealing them out instead means both monitors
 * are used, which is the point of having two.
 *
 * Each output keeps the workspace it is currently displaying, so the thumbnail
 * of what you were just looking at is on the screen you were looking at. The
 * rest are dealt round-robin in order. */
function overviewAssignment() {
  /* Every workspace, not only the occupied ones. An overview is how you get
     somewhere, and the empty workspace you want to move a window to has to be
     visible to be a target. It also keeps the grid a grid: with one workspace
     in use the alternative is a single cell at almost full size, which looks
     like nothing happened. */
  const names = [...outputs.keys()];
  const assignment = new Map(names.map((name) => [name, []]));
  /* No outputs, no grid: there is no name to deal a workspace to. */
  if (names.length === 0) return assignment;

  const remaining = sortedWorkspaceIds();
  for (const name of names) {
    const own = outputs.get(name).workspace;
    const at = remaining.indexOf(own);
    if (at >= 0) {
      remaining.splice(at, 1);
      assignment.get(name).push(own);
    }
  }

  let turn = 0;
  for (const n of remaining) {
    assignment.get(names[turn % names.length]).push(n);
    turn++;
  }

  for (const list of assignment.values()) list.sort((a, b) => a - b);
  return assignment;
}

function renderOverview(output, list) {
  const grid = document.createElement('div');
  grid.className = 'overview';

  if (list.length === 0) return grid;
  const area = output.windowsEl.getBoundingClientRect();
  if (!area || !Number.isFinite(area.width) || !Number.isFinite(area.height)
      || area.width <= 0 || area.height <= 0) {
    return grid;
  }

  /* Squarish grid: enough columns that the thumbnails stay wide rather than
     tall, since an output is wider than it is high. */
  const columns = Math.ceil(Math.sqrt(list.length)) || 1;
  const rows = Math.ceil(list.length / columns);

  /* Each thumbnail is a picture of a monitor, so it is shaped like one.
   *
   * The grid tracks are whatever shape the grid is divided into, which on an
   * ultrawide with four workspaces is nothing like the output: the miniature
   * inside was scaled to fit and pinned to the top left, so every thumbnail
   * was a monitor-shaped image in the corner of a differently-shaped box, with
   * dead space down one side. Sizing the box from the output's own ratio makes
   * the two the same thing, and the miniature then fills it exactly.
   *
   * The gaps and the padding come out of the available space first — they are
   * `--gap * 2` in the stylesheet, and a track worked out without them is wider
   * than the track that gets laid out, which puts the last column off the edge. */
  const spacing = gapPx() * 2;
  const trackWidth = (area.width - spacing * (columns + 1)) / columns;
  const trackHeight = (area.height - spacing * (rows + 1)) / rows;
  const ratio = area.width / area.height;
  /* Whichever of the two runs out first, so the box fits its track in both
     directions and keeps the ratio. */
  const thumbWidth = Math.max(0, Math.min(trackWidth, trackHeight * ratio));
  const thumbHeight = ratio > 0 ? thumbWidth / ratio : 0;
  const scale = thumbWidth / area.width;
  if (!Number.isFinite(scale) || scale <= 0) return grid;

  grid.style.gridTemplateColumns = `repeat(${columns}, 1fr)`;
  /* Explicit rows as well, so the tracks are even and the last row is the
     same height as the others rather than being sized by its content — which
     is what decides whether the grid reads as centred. */
  grid.style.gridTemplateRows = `repeat(${rows}, 1fr)`;

  /* And the same overview for an engine that has no grid — Servo, today. The
     two declarations above are dropped there and `@supports not (display:
     grid)` in shell.css lays the thumbnails out as a wrapping flex row
     instead; what that needs from here is the width one full row takes, or it
     wraps wherever the output's width happens to run out. Ceiled, because the
     track arithmetic makes `columns` of them fit exactly and a fraction over
     wraps a row one thumbnail early.

     Asked of the engine rather than assumed: this is the one thing the
     stylesheet cannot tell the script. An engine too old to answer at all is
     treated as having no grid, which costs it a layout it can do and gives it
     a desktop either way. */
  if (!(typeof CSS === 'object' && CSS.supports
        && CSS.supports('display', 'grid'))) {
    grid.style.maxWidth =
      `${Math.ceil(columns * thumbWidth + (columns + 1) * spacing)}px`;
    grid.style.marginInline = 'auto';
  }

  for (const n of list) {
    const cell = document.createElement('div');
    cell.className = 'thumb'
      + (n === output.workspace ? ' current' : '')
      + (idsOf(n).length === 0 ? ' empty-workspace' : '');

    const label = document.createElement('span');
    label.className = 'thumb-label';
    label.textContent = String(n);
    cell.append(label);

    /* The box is the monitor's shape, and centred in its track by the grid's
       `place-items` — a thumbnail that fills its track would not need this,
       and one that keeps a ratio always has slack in one direction. */
    cell.style.width = `${thumbWidth}px`;
    cell.style.height = `${thumbHeight}px`;

    const inner = document.createElement('div');
    inner.className = 'thumb-inner';
    inner.style.width = `${area.width}px`;
    inner.style.height = `${area.height}px`;
    inner.style.transform = `scale(${scale})`;

    const root = workspaces.get(n);
    const prevRendering = renderingWorkspace;
    renderingWorkspace = n;
    let rendered = null;
    try {
      rendered = root
        ? (layoutModeOf(n) === 'scrolling'
          ? renderStrip(root, { ...output, workspace: n },
            { width: area.width, height: area.height })
          : renderTree(root))
        : null;
    } finally {
      renderingWorkspace = prevRendering;
    }
    if (rendered) inner.append(rendered);

    /* Floating windows belong to the thumbnail of their own workspace too. */
    for (const [id, floating, view] of floatingEntries()) {
      if (floating.workspace !== n || isMinimized(id)) continue;
      view.el.classList.add('floating');
      Object.assign(view.el.style, {
        left: `${floating.x}px`, top: `${floating.y}px`,
        width: `${floating.width}px`, height: `${floating.height}px`,
      });
      inner.append(view.el);
      renderedIds.add(id);
    }

    /* Everything drawn in this thumbnail is drawn at its scale, and clipped to
       the thumbnail rather than to the whole output — otherwise a window whose
       layout overflows spills across its neighbours, since the surfaces the
       compositor draws are not bounded by the thumbnail's `overflow: hidden`. */
    for (const id of idsOf(n)) {
      /* Not every leaf has a window: a restored session leaves slots in the
         tree for applications that have not come back yet. */
      const view = views.get(id);
      if (view) view.overview = { scale, cell };
    }

    overviewThumbs.set(n, cell);

    cell.append(inner);
    cell.addEventListener('mousedown', () => {
      /* Switch the output the thumbnail is on, not whichever was last active:
         clicking a workspace on the right monitor means you want it there. */
      setOverview(false);
      setActiveOutput(output.name);
      /* The workspace already showing is not a switch: `switchWorkspace`
         treats "already there" as auto-back-and-forth and would take you to
         the previous workspace instead of just closing the overview. */
      if (output.workspace !== n) switchWorkspace(output.name, n);
    });
    grid.append(cell);
  }

  return grid;
}

/* ------------------------------------------------------------------------
 * Scrolling strip actions
 * --------------------------------------------------------------------- */

/* The column holding a window, as an index into the strip. */
function columnIndexOf(workspace, id) {
  const root = workspaceRoot(workspace);
  return root.children.findIndex((column) => column.type === 'leaf'
    ? column.id === id
    : [...walk(column)].some(([leaf]) => leaf.id === id));
}

function focusedWorkspace() {
  return focusedId != null ? workspaceOf(focusedId) : null;
}

/* Step onto the monitor in this direction, if that is allowed.
 *
 * Every way out of scrollFocus goes through here rather than calling
 * focusOutputDirection itself, so the setting cannot be honoured at one edge
 * of the strip and forgotten at another. An explicit `output.focus` binding
 * still crosses: asking for the next monitor by name is not the same as
 * falling off the end of this one, and only the second is a surprise. */
function crossToOutput(direction) {
  if (!focusCrossesOutputs) return;
  /* Only the four that name an edge. `next` and `prev` step through the strip
     and wrap at its ends, so falling off one is not a direction to carry onto
     another monitor — and `adjacentOutput('next')` would be a search for a
     screen in a direction that does not exist. */
  if (!['left', 'right', 'up', 'down'].includes(direction)) return;
  focusOutputDirection(direction);
}

/* Move focus along the strip, or up and down inside the focused column. The
 * compositor cannot do this itself here: the column you are moving to is
 * usually scrolled off screen, and directional focus works from what is on it. */
function scrollFocus(direction) {
  const workspace = focusedWorkspace();

  /* Nothing focused, or nothing on this workspace: the keypress still means
     "go that way", so it falls through to the monitor in that direction — the
     same thing the compositor's own directional focus does when it finds no
     window. */
  if (workspace === null) {
    crossToOutput(direction);
    return;
  }

  const root = workspaceRoot(workspace);
  const columns = root.children;
  if (columns.length === 0) {
    crossToOutput(direction);
    return;
  }

  /* The first leaf of a column, or null for one with nothing under it. */
  const firstOf = (column) => {
    if (column.type === 'leaf') return column.id;
    const first = [...walk(column)][0];
    return first ? first[0].id : null;
  };

  /* Step through every window on the strip, in strip order, wrapping at the
     ends. Mod4+Tab, which the compositor answers itself where every window is
     drawn — and cannot here, for the reason this function exists: a column
     scrolled off the screen is reported as not on it, and the compositor's own
     cycle walks what is on screen. Tabbing could therefore reach the columns
     either side of the view and nothing beyond them. */
  if (direction === 'next' || direction === 'prev') {
    const leaves = columns.flatMap((column) => column.type === 'leaf'
      ? [column.id] : [...walk(column)].map(([leaf]) => leaf.id));
    if (leaves.length === 0) return;
    const at = focusedId != null ? leaves.indexOf(focusedId) : -1;
    const step = direction === 'next' ? 1 : -1;
    const to = at < 0
      ? (direction === 'next' ? 0 : leaves.length - 1)
      : (at + step + leaves.length) % leaves.length;
    send({ type: 'view.focus', id: leaves[to] });
    return;
  }

  if (direction === 'first' || direction === 'last') {
    const id = firstOf(columns[direction === 'first' ? 0 : columns.length - 1]);
    if (id != null) send({ type: 'view.focus', id });
    return;
  }

  const index = columnIndexOf(workspace, focusedId);

  if (direction === 'left' || direction === 'right') {
    const step = direction === 'right' ? 1 : -1;
    let next = index + step;
    /* A column with no live window left in it draws nothing; step over it
       rather than sending focus to null. */
    while (next >= 0 && next < columns.length && firstOf(columns[next]) == null) {
      next += step;
    }
    /* Off the end of the strip is not a dead end: carry on to the next
       monitor, which is what the same keys do when tiling. Without this the
       leftmost and rightmost columns trapped focus on one screen. */
    if (next < 0 || next >= columns.length) {
      crossToOutput(direction);
      return;
    }
    send({ type: 'view.focus', id: firstOf(columns[next]) });
    return;
  }

  /* Up and down stay inside the column, and fall through to the monitor above
     or below once there is nothing left to step onto. */
  const column = columns[index];
  const leaves = column && column.type !== 'leaf'
    ? [...walk(column)].map(([leaf]) => leaf) : [];
  const at = leaves.findIndex((leaf) => leaf.id === focusedId);
  const next = at + (direction === 'down' ? 1 : -1);

  if (at < 0 || next < 0 || next >= leaves.length) {
    crossToOutput(direction);
    return;
  }
  send({ type: 'view.focus', id: leaves[next].id });
}

/* Move the focused window along the strip, or within its column. Moving left or
 * right carries the whole window into the neighbouring position as its own
 * column, which is what niri does. */
function scrollMove(direction, targetId = focusedId) {
  if (targetId == null) return false;
  dissolveSwallow(targetId);
  const workspace = workspaceOf(targetId);
  if (workspace === null) return false;

  const root = workspaceRoot(workspace);
  const index = columnIndexOf(workspace, targetId);
  if (index < 0) return false;

  if (direction === 'left' || direction === 'right') {
    const target = index + (direction === 'right' ? 1 : -1);
    if (target < 0 || target >= root.children.length) return false;
    const [column] = root.children.splice(index, 1);
    root.children.splice(target, 0, column);
    treeGeneration++;
    relayoutAll();
    return true;
  }

  const column = root.children[index];
  if (column.type === 'leaf') return false;

  const at = column.children.findIndex((child) =>
    child.type === 'leaf' && child.id === targetId);
  const target = at + (direction === 'down' ? 1 : -1);
  if (at < 0 || target < 0 || target >= column.children.length) return false;

  [column.children[at], column.children[target]] =
    [column.children[target], column.children[at]];
  treeGeneration++;
  relayoutAll();
  return true;
}

function colContainsAnySelected(column) {
  if (!column) return false;
  if (column.type === 'leaf') return selectedIds.has(column.id);
  return [...walk(column)].some(([leaf]) => selectedIds.has(leaf.id));
}

function scrollMoveSelected(direction) {
  for (const id of selectedIds) dissolveSwallow(id);
  const ws = activeWorkspace();
  if (ws === null) return false;

  const root = workspaceRoot(ws);
  if (!root || root.children.length === 0) return false;

  const columns = root.children;
  const selectedIndices = [];
  columns.forEach((col, idx) => {
    if (colContainsAnySelected(col)) selectedIndices.push(idx);
  });

  if (selectedIndices.length === 0) {
    if (focusedId != null) return scrollMove(direction, focusedId);
    return false;
  }

  if (direction === 'left' || direction === 'right') {
    const isRight = direction === 'right';
    const edgeIdx = isRight ? selectedIndices[selectedIndices.length - 1] : selectedIndices[0];
    const targetIdx = edgeIdx + (isRight ? 1 : -1);
    if (targetIdx >= 0 && targetIdx < columns.length) {
      const targetCol = columns[targetIdx];
      const selectedSet = new Set(selectedIndices);
      const selectedCols = columns.filter((_, idx) => selectedSet.has(idx));
      const remainingCols = columns.filter((_, idx) => !selectedSet.has(idx));

      const insertPos = remainingCols.indexOf(targetCol) + (isRight ? 1 : 0);
      remainingCols.splice(insertPos, 0, ...selectedCols);
      root.children = remainingCols;
      treeGeneration++;
      relayoutAll();
      return true;
    }
    let moved = false;
    for (const id of Array.from(selectedIds)) {
      if (moveViewToOutput(id, direction)) moved = true;
    }
    return moved;
  }

  if (direction === 'up' || direction === 'down') {
    let moved = false;
    for (const col of columns) {
      if (col.type === 'split' && colContainsAnySelected(col)) {
        const leaves = col.children;
        const selInCol = leaves.map((c, i) => (c.type === 'leaf' && selectedIds.has(c.id)) ? i : -1).filter(i => i >= 0);
        if (selInCol.length > 0) {
          if (direction === 'down') {
            const last = selInCol[selInCol.length - 1];
            if (last < leaves.length - 1) {
              [leaves[last], leaves[last + 1]] = [leaves[last + 1], leaves[last]];
              moved = true;
            }
          } else if (direction === 'up') {
            const first = selInCol[0];
            if (first > 0) {
              [leaves[first], leaves[first - 1]] = [leaves[first - 1], leaves[first]];
              moved = true;
            }
          }
        }
      }
    }
    if (moved) {
      treeGeneration++;
      relayoutAll();
      return true;
    }
  }

  return false;
}

/* Pull the first window of the next column into this one, stacking it below the
 * focused window. The inverse of expel, and the pair is how columns are built
 * up and taken apart without a tree to split. */
function consumeWindow() {
  dissolveSwallow(focusedId);
  const workspace = focusedWorkspace();
  if (workspace === null) return;

  const root = workspaceRoot(workspace);
  const index = columnIndexOf(workspace, focusedId);
  if (index < 0 || index + 1 >= root.children.length) return;

  const next = root.children[index + 1];
  let moved;
  if (next.type === 'leaf') {
    moved = next;
    root.children.splice(index + 1, 1);
  } else {
    moved = next.children.shift();
    if (next.children.length === 0) root.children.splice(index + 1, 1);
  }
  if (!moved) return;

  let column = root.children[index];
  if (column.type === 'leaf') {
    /* A single-window column becomes a real stack the moment it holds two. */
    const stack = newSplit('vertical');
    stack.width = column.width ?? COLUMN_WIDTHS[1];
    stack.children = [column];
    root.children[index] = stack;
    column = stack;
  }
  column.children.push(moved);

  treeGeneration++;
  relayoutAll();
}

/* Push the focused window out of its column into one of its own, to the right. */
function expelWindow() {
  dissolveSwallow(focusedId);
  const workspace = focusedWorkspace();
  if (workspace === null) return;

  const root = workspaceRoot(workspace);
  const index = columnIndexOf(workspace, focusedId);
  if (index < 0) return;

  const column = root.children[index];
  if (column.type === 'leaf') return; // already alone

  const at = column.children.findIndex((child) =>
    child.type === 'leaf' && child.id === focusedId);
  if (at < 0) return;

  const [moved] = column.children.splice(at, 1);
  moved.width = column.width ?? COLUMN_WIDTHS[1];

  if (column.children.length === 0) {
    /* The last window in the column left it: the column is gone, and the
       moved window takes its place rather than leaving an empty split in the
       strip for focus to step onto. */
    root.children.splice(index, 1, moved);
  } else {
    root.children.splice(index + 1, 0, moved);
    if (column.children.length === 1 && column.children[0].type === 'leaf') {
      /* One window left: collapse the stack back to a plain column. */
      const only = column.children[0];
      only.width = column.width;
      root.children[index] = only;
    }
  }

  treeGeneration++;
  relayoutAll();
}

/* Step the focused column through the width presets. Widening a column pushes
 * the rest of the strip along rather than taking space from a neighbour. */
function cycleColumnWidth() {
  const workspace = focusedWorkspace();
  if (workspace === null) return;

  /* A maximized window is drawn outside the strip at the whole output, so
     cycling the column it sits in changes nothing about what is on screen —
     the window stays at 100% however many presets pass. A client can enter
     that state on its own (Steam asks for _NET_WM_STATE_MAXIMIZED on
     launch), and nothing about the window's own size says so. Resizing is
     the user taking the size back, so the cycle leaves maximize first; the
     client keeps no say about a state it did not ask to keep. */
  if (isMaximized(focusedId)) setMaximized(focusedId, false);

  const root = workspaceRoot(workspace);
  const column = root.children[columnIndexOf(workspace, focusedId)];
  if (!column) return;

  const current = COLUMN_WIDTHS.indexOf(column.width ?? COLUMN_WIDTHS[1]);
  column.width = COLUMN_WIDTHS[(current + 1) % COLUMN_WIDTHS.length];
  relayoutAll();
}

/* The same for the focused window's share of its column's height. */
function cycleWindowHeight() {
  const workspace = focusedWorkspace();
  if (workspace === null) return;

  // A maximized window's height is the output's, like its width: cycling
  // the share cannot reach it. See cycleColumnWidth for why the resize
  // leaves maximize first.
  if (isMaximized(focusedId)) setMaximized(focusedId, false);

  const found = findLeaf(focusedId);
  if (!found || found.parent.children.length < 2) return;

  const current = COLUMN_HEIGHTS.indexOf(found.leaf.weight);
  const next = COLUMN_HEIGHTS[(current + 1) % COLUMN_HEIGHTS.length];
  /* Weights are relative within the column, so this is a share rather than a
     fraction of the screen — the same number reads as roughly the same size. */
  found.leaf.weight = next * found.parent.children.length;
  relayoutAll();
}
