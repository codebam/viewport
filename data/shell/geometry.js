/* SPDX-License-Identifier: MIT
 *
 * Measuring where the browser put things, and telling the compositor.
 *
 * The hinge of the whole design: a window's frame is DOM, its contents are a
 * surface the compositor draws, and this is what keeps the two in the same
 * place. Geometry is measured, never assumed.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

/* One layout query per element per frame, rather than one per call.
 *
 * A pump frame measures every window: its hole, the area it is clipped to and,
 * when it is lifted, its frame. The area is the same element for every window
 * on an output, so a desk of eight windows asked for the same rectangle eight
 * times. In a browser where layout is a thread — Servo — each of those is a
 * cross-thread query and not a field read, and the shell was making 421 of
 * them a second while painting 26 frames.
 *
 * Only a pass that does not write is allowed to use this. reportGeometry
 * measures and sends IPC, and IPC touches no DOM, so a whole pump frame is one
 * such pass; flipFrom is not, and reads live. Outside a pass measureOf is a
 * plain getBoundingClientRect, which is what every other caller gets.
 */
let measurePass = null;

function measureOf(el) {
  if (!measurePass) return el.getBoundingClientRect();
  let rect = measurePass.get(el);
  if (!rect) {
    rect = el.getBoundingClientRect();
    measurePass.set(el, rect);
  }
  return rect;
}

/* Everything measured between these two answers from one layout. Nothing
   between them may write to the DOM: a pass that outlives a style change hands
   back where things used to be. */
function beginMeasurePass() {
  measurePass = new Map();
}

function endMeasurePass() {
  measurePass = null;
}

function windowsAreaOf(workspace) {
  const name = hostOfWorkspace(workspace);
  const output = name !== null ? outputs.get(name) : null;
  if (!output) return null;

  const rect = measureOf(output.windowsEl);
  if (!rect || !Number.isFinite(rect.left) || !Number.isFinite(rect.top)
      || !Number.isFinite(rect.width) || !Number.isFinite(rect.height)) {
    return null;
  }
  return {
    left: rect.left, top: rect.top,
    right: rect.left + rect.width, bottom: rect.top + rect.height,
  };
}

/* The strip's content box: the `.windows` border box less the edge
   padding the strip and the tiling tree live inside. It is the reference
   for whether a tiled window is parked off the strip — wholly outside it
   a window sits in the padding, which is shell-drawn desktop, not window,
   and must show nothing of itself there. A window that overlaps it may
   run past its edges into the padding (see clipAreaFor), where the CSS
   `overflow: hidden` on `.windows` clips at the border box. Floating
   windows keep the border box outright: their rect is in that space and
   may sit over a gap by design. */
function windowsContentAreaOf(workspace) {
  const area = windowsAreaOf(workspace);
  if (!area) return null;
  const rawPad = edgeGapPx(workspace);
  const pad = Number.isFinite(rawPad) ? Math.max(0, rawPad) : 0;
  const left = area.left + pad;
  const top = area.top + pad;
  return {
    left,
    top,
    right: Math.max(left, area.right - pad),
    bottom: Math.max(top, area.bottom - pad),
  };
}

/* The gaps between a floating window and the reserved area's edges, from the
   workspace's `float_gaps` rule. Hyprland's `css_gaps`: the message carries the
   four sides already resolved, so this only has to be defensive about values a
   hand-written rule can still make nonsense — a non-number is absent, and a
   negative side is treated as absent rather than as a gap that pulls the window
   into the monitor's bezel. */
function floatGapsOf(workspace) {
  const rule = workspaceRule(workspace);
  const gaps = rule?.float_gaps;
  const zero = { top: 0, right: 0, bottom: 0, left: 0 };
  if (!gaps || typeof gaps !== 'object') return zero;
  const side = (name) => {
    const value = Number(gaps[name]);
    return Number.isFinite(value) && value > 0 ? Math.round(value) : 0;
  };
  return {
    top: side('top'), right: side('right'),
    bottom: side('bottom'), left: side('left'),
  };
}

/* How much of a window falls inside its output or layout cell.
 *
 * A scrolled strip pushes columns past the edge, and `overflow: hidden`
 * does not help: it bounds what the *shell* paints, and the window is a real
 * Wayland surface the compositor draws itself. Left unclipped, a column
 * scrolled off the left of one monitor appears on the monitor beside it.
 * In the overview a window is bounded by its thumbnail, not by the output.
 * In solar's Lagrange field it is bounded by the monitor it was parked on,
 * which is not the one showing its workspace — clipped against that, a
 * parked window would be cropped away entirely.
 *
 * A tiled window is bounded by the content box only when it does not
 * overlap it at all: parked wholly in the edge padding (a column just
 * past the content edge, which an outer gap still produces beside a
 * full-width column) it reports an empty clip and shows nothing of itself
 * in the gap. One that overlaps the content box and runs past its edge —
 * a scrolling column wider than the space left for it, a panned canvas
 * window — is bounded by the border box instead, matching the CSS
 * `overflow: hidden` that clips the shell's own painting there, so it is
 * drawn all the way to the output edge rather than stopping a gap short
 * with wallpaper showing through the transparent hole. `inset` is the
 * window's measured screen rect, the same one the clip is intersected
 * with in reportGeometry. */
function clipAreaFor(id, view, inset = null) {
  const specialOutput = view.special
    ? outputs.get(view.specialOutput)?.windowsEl ?? null : null;
  const covering = !overviewActive && isFullscreen(id);
  const cell = view.overview?.cell
    ?? (covering ? null : view.solar?.cell)
    ?? specialOutput;
  if (cell) {
    const r = measureOf(cell);
    return {
      left: r.left, top: r.top,
      right: r.left + r.width, bottom: r.top + r.height,
    };
  }
  const workspace = workspaceOf(id);
  if (isFloating(id) || covering) return windowsAreaOf(workspace);

  const content = windowsContentAreaOf(workspace);
  if (!content || !inset
      || !Number.isFinite(inset.left) || !Number.isFinite(inset.top)
      || !Number.isFinite(inset.right) || !Number.isFinite(inset.bottom)) {
    return content;
  }
  const overlapsContent = inset.left < content.right && inset.right > content.left
    && inset.top < content.bottom && inset.bottom > content.top;
  return overlapsContent ? windowsAreaOf(workspace) : content;
}

/* Intersect on screen, where the window is drawn — with a scale in effect
 * the measured rect is much smaller than the window's real size, so
 * intersecting the real size against screen coordinates would clip almost
 * everything away and, at zero width, hide the window entirely.
 *
 * The result is then converted back into the window's own coordinates,
 * which is the space the compositor expects and the only one that means
 * anything to the client's buffer. Measured against the inset rect and
 * inwards again at the output edge so a clip never hands back overhang. */
function intersectClipRect(inset, box, scale, area) {
  if (!area || !Number.isFinite(area.left) || !Number.isFinite(area.top)
      || !Number.isFinite(area.right) || !Number.isFinite(area.bottom)
      || !Number.isFinite(scale) || scale <= 0) {
    return null;
  }
  const left = Math.max(inset.left, Math.ceil(area.left));
  const top = Math.max(inset.top, Math.ceil(area.top));
  const right = Math.min(inset.right, Math.floor(area.right));
  const bottom = Math.min(inset.bottom, Math.floor(area.bottom));
  const x = snapI32(box.x + (left - inset.left) / scale);
  const y = snapI32(box.y + (top - inset.top) / scale);
  const clipRight = snapI32(box.x + (right - inset.left) / scale);
  const clipBottom = snapI32(box.y + (bottom - inset.top) / scale);
  if (x === null || y === null || clipRight === null || clipBottom === null) {
    return null;
  }

  return {
    x,
    y,
    width: Math.max(0, clipRight - x),
    height: Math.max(0, clipBottom - y),
  };
}

/* The frame the shell drew around a lifted window, so the compositor can
 * draw that piece of the shell above the windows underneath it.
 *
 * Everything the shell paints is under every client surface — the windows
 * are holes in one buffer — so a border that falls inside another window's
 * hole is covered by that client. Bounded by the output area because
 * `.desktop` is `overflow: hidden` while getBoundingClientRect measures the
 * unclipped element: reporting a frame reaching onto a neighbouring monitor
 * would lift that monitor's desktop pixels above its own windows. */
function liftedFrameRect(view, area) {
  const frameEl = view.el ? measureOf(view.el) : null;
  if (!frameEl || !Number.isFinite(frameEl.left) || !Number.isFinite(frameEl.top)
      || !Number.isFinite(frameEl.width) || !Number.isFinite(frameEl.height)) {
    return null;
  }
  const frame = edgeSnapRect(frameEl.left, frameEl.top, frameEl.width, frameEl.height);
  if (!frame) return null;
  if (!area) return frame;
  const areaLeft = snapI32(area.left);
  const areaTop = snapI32(area.top);
  const areaRight = snapI32(area.right);
  const areaBottom = snapI32(area.bottom);
  if (areaLeft === null || areaTop === null || areaRight === null || areaBottom === null) {
    return frame;
  }
  const left = Math.max(frame.x, areaLeft);
  const top = Math.max(frame.y, areaTop);
  const right = Math.min(frame.x + frame.width, areaRight);
  const bottom = Math.min(frame.y + frame.height, areaBottom);
  return right > left && bottom > top
    ? { x: left, y: top, width: right - left, height: bottom - top }
    : null;
}

/* Smart radius and workspace appearance rules: whether this window is being
 * drawn square and borderless. The stylesheet rounds the frame and the
 * compositor crops the client, so the compositor has to be told what CSS
 * decided via `square`. A workspace's `decorate: false` implies no border
 * while rounding stays its own `no_rounding` rule. Applied before the
 * unchanged-geometry early return so a rule change updates classes even when
 * the rect does not move. */
function applyWorkspaceAppearance(id, view) {
  const workspace = workspaceOf(id);
  const wsAppearance = workspaceRule(workspace);
  const wsBare = wsAppearance.decorate === false;
  const wsNoBorder = wsBare || wsAppearance.no_border === true;
  const wsNoRounding = wsAppearance.no_rounding === true;
  if (view.el) {
    view.el.classList.toggle('ws-no-border', wsNoBorder);
    view.el.classList.toggle('ws-no-rounding', wsNoRounding);
  }
  return !overviewActive
    && (wsNoRounding || (smartRadius() && singleWindowOn(workspace)));
}

function sameReportedGeometry(view, box, scale, clip, frame, floating, square) {
  const prev = view.box;
  return Boolean(prev) && prev.x === box.x && prev.y === box.y
    && prev.width === box.width && prev.height === box.height
    && prev.scale === scale && sameBox(view.clip, clip)
    && sameBox(view.frame, frame) && view.reportedFloating === floating
    && view.reportedSquare === square;
}

function retractVisibleOnce(id, view, why) {
  /* Only on the visible-to-invisible edge, matching the hide path in
     syncViewsState: `view.box` is the last state reported to the compositor,
     so a zero-rect or hidden view emits the retraction once instead of every
     frame. */
  if (view.box !== null) {
    view.box = null;
    send({ type: 'view.visible', id, visible: false });
    vpdbg('visible', { id, visible: false, why });
  }
  return false;
}

/* Returns whether a view.layout was sent, which is what pumpGeometry() reads
   to decide the layout is still moving. Every path answers that one question:
   a window that vanished, one measured at zero size and one that has not moved
   all report false, however different their reasons. */
function reportGeometry(id) {
  const view = views.get(id);
  if (!view) return false;
  if (view.el?.hidden || view.el?.isConnected === false) {
    return retractVisibleOnce(id, view, 'hidden');
  }

  const rect = measureOf(view.viewport);
  if (!rect || !Number.isFinite(rect.left) || !Number.isFinite(rect.top)
      || !Number.isFinite(rect.width) || !Number.isFinite(rect.height)) {
    return retractVisibleOnce(id, view, 'non-finite-rect');
  }
  /* A layout may scale the window (overview thumbnails, solar's outer orbits,
     the canvas plane); an entrance scales on top of that, so the two multiply.
     The compositor is told the real client size and the product scale. */
  const layoutScale = view.overview?.scale ?? view.solar?.scale
    ?? view.canvas?.scale ?? 1;
  const scale = layoutScale * (view.entrance?.scale ?? 1);
  if (!Number.isFinite(scale) || scale <= 0) {
    return retractVisibleOnce(id, view, 'invalid-scale');
  }
  /* Whole device pixels *inside* the measured rect (rounding inwards so the
     client never covers a 1px frame border); sizes stay divided by scale. */
  const inset = {
    left: snapI32(Math.ceil(rect.left)),
    top: snapI32(Math.ceil(rect.top)),
    right: snapI32(Math.floor(rect.left + rect.width)),
    bottom: snapI32(Math.floor(rect.top + rect.height)),
  };
  if (inset.left === null || inset.top === null
      || inset.right === null || inset.bottom === null) {
    return retractVisibleOnce(id, view, 'overflow-rect');
  }
  const box = {
    x: inset.left,
    y: inset.top,
    width: snapI32((inset.right - inset.left) / scale),
    height: snapI32((inset.bottom - inset.top) / scale),
  };

  if (box.width === null || box.height === null
      || box.width <= 0 || box.height <= 0) {
    return retractVisibleOnce(id, view, 'zero-rect');
  }

  /* Lifted: floating windows, solar's sun, the canvas's focused window, or a
     fullscreen window covering its output. Forwarded as `floating` so the
     compositor raises it into the upper band above tiled windows (and so a
     fullscreen tiled game is not left behind floating windows). A fullscreen
     window paints no border, so it never lifts a shell frame. */
  const fullscreen = !overviewActive && isFullscreen(id);
  const lifted = !overviewActive && (isFloating(id) || view.solar?.lift === true
    || view.canvas?.lift === true);
  const area = clipAreaFor(id, view, inset);
  const clip = intersectClipRect(inset, box, scale, area);
  const frame = (!fullscreen && lifted) ? liftedFrameRect(view, area) : null;
  const floating = lifted || fullscreen;
  const square = applyWorkspaceAppearance(id, view);

  if (sameReportedGeometry(view, box, scale, clip, frame, floating, square)) {
    return false;
  }

  view.box = { ...box, scale };
  view.clip = clip;
  view.frame = frame;
  view.reportedFloating = floating;
  view.reportedSquare = square;

  const message = { type: 'view.layout', id, ...box };
  if (scale !== 1) message.scale = scale;
  if (clip) message.clip = clip;
  if (frame) message.frame = frame;
  if (floating) message.floating = true;
  if (square) message.square = true;
  send(message);
  vpdbg('layout', { id, x: box.x, y: box.y, w: box.width, h: box.height,
    scale, clip, floating, square });
  return true;
}

/* Keep reporting geometry while the layout is still moving.
 *
 * Window frames are CSS, so they animate for free — but a window's *contents*
 * are a real surface the compositor draws at whatever rect it was last told.
 * Sampling once after a relayout would slide the frame smoothly and snap the
 * contents straight to the destination, which looks worse than no animation at
 * all. So geometry is resampled every frame until it stops changing.
 *
 * Self-terminating rather than tied to transition events: transitions get
 * interrupted, replaced and cancelled constantly while dragging, and a missed
 * `transitionend` would leave a window stranded mid-flight. A few extra frames
 * of sampling after everything settles is the cheaper mistake. */
const PUMP_IDLE_FRAMES = 3;
/* Hard ceiling, in wall-clock milliseconds rather than frames: a frame count
 * shrinks with the refresh rate — sixty frames is a quarter of a second at
 * 240Hz, not the "about a second" it was written as — and a pump that expires
 * mid-slide leaves the compositor holding a rectangle from mid-flight.
 * Rounding can leave two windows disagreeing by a pixel forever, and a
 * permanently spinning frame callback that sends IPC on every tick is a worse
 * bug than a window settling a frame late, so the ceiling stays; it is just
 * measured in the unit the animations are. */
const PUMP_MAX_MS = 3000;
/* A stalled frame pipeline stops requestAnimationFrame without stopping the
 * animations: under VRR the frame clock can sleep between shell commits, and
 * a transition paused mid-flight then looks exactly like a layout that
 * settled — three frames of nothing changing. The pump used to stop there,
 * and when the transition later resumed and landed, nothing measured it
 * again: the compositor kept drawing the mid-flight rectangle until some
 * unrelated relayout (revealing the bar, say) re-sent the geometry. A timer
 * fires even when frames do not, so the pump keeps measuring through the
 * stall and catches the rectangle the transition lands on. */
/* Not 120: the gesture idle timer owns that number, and tests pick it out of
   the timer list by its milliseconds. */
const PUMP_WATCHDOG_MS = 100;
/* The outer bound on one bout, stalls included. Every animation the shell
   runs is finite by construction, so ten seconds is already far past anything
   legitimate; it exists so a transition that never ends cannot spin the pump
   for the life of the session. */
const PUMP_HARD_MAX_MS = 10000;
const pumpNow = () => (typeof performance !== 'undefined' && performance.now
  ? performance.now() : Date.now());
let pumpArmedAt = 0;
let pumpRemaining = 0;
/* Module scope rather than a local of pumpGeometry, so re-arming a pump that
   is already running starts the ceiling over — see pumpGeometry. */
let pumpDeadline = 0;
let pumpLastStep = 0;
let pumping = false;

/* Whether a transition is still running on something whose rectangle the
   compositor is told about: the strip's scroll and the windows' FLIP. Idle
   frames mean "settled" only with nothing in flight — and a paused animation
   is in flight too, which is the case idle frames alone misread. The
   wallpaper and the bar animate outside the windows area and are none of the
   geometry pump's business, so only their strips and windows count. */
function layoutInFlight() {
  if (typeof document.getAnimations !== 'function') return false;
  return document.getAnimations().some((animation) => {
    const target = animation.effect && animation.effect.target;
    return Boolean(target && target.classList)
      && (target.classList.contains('strip')
        || target.classList.contains('window'));
  });
}

/* Animate the move from an old layout to a new one, by inverting it.
 *
 * The tree is rebuilt from scratch on every relayout, so a window's new
 * position arrives as a fresh set of parent elements — there is no property
 * change on a retained element for CSS to transition, which is why simply
 * declaring a transition animated nothing at all. The window elements
 * themselves *are* retained though, so the standard trick works: measure where
 * each one was, let the new layout land, then offset it back to where it came
 * from and release it.
 *
 * Position only, deliberately. A window's contents are a real surface, and the
 * compositor follows the frame by resizing the client — so animating size would
 * ask every client to relayout itself sixty times a second for the duration.
 * Sliding costs nothing extra; growing would cost a great deal. */
function flipFrom(before) {
  if (reducedMotion()) {
    /* Still has to reach its destination, just without the journey. */
    releaseStrips();
    return;
  }

  const strips = pendingStrips();

  /* Measure every window, then move every window — rather than measuring and
     moving one at a time.
   *
   * Interleaved, each `style.transform` invalidates the layout the next
   * `getBoundingClientRect` needs, so a relayout of eight windows is eight
   * layouts instead of one. That is a wasted millisecond in a browser whose
   * layout is a function call and a great deal more in one where it is a
   * thread: this is the same read-then-write split that the forced reflow
   * below is careful about, applied to the loop that precedes it. */
  const offsets = [];
  for (const [id, view] of views) {
    if (view.el.hidden) continue;
    /* A fullscreen window is laid out at the output's rectangle and is not on
     * the plane, so there is no journey for it to make — and animating one is
     * worse than idle. The pump below feeds the compositor the frame's rect
     * every frame, so a window sliding in from a tile is resized and moved
     * under the client while its fullscreen handshake is still in progress;
     * wine reads any rectangle that is not the fullscreen one as the request
     * having been refused and takes itself back out of fullscreen. */
    if (fullscreenOn(workspaceOf(id)) === id) continue;
    const from = before.get(id);
    /* Was hidden, or is new: nothing to animate from. A window joins `views`
       before its element leaves the template's fragment, and a detached
       element measures all zeros — a truthy rectangle, so testing for absence
       alone flipped every new window in from the page origin, and the pump
       below duly told the compositor it was in the corner. */
    if (!from || (from.width === 0 && from.height === 0)) continue;

    const to = view.el.getBoundingClientRect();
    const dx = from.left - to.left;
    const dy = from.top - to.top;
    if (dx === 0 && dy === 0) continue;

    offsets.push([id, view.el, dx, dy]);
  }

  vpdbg('flip', { windows: offsets.length, strips: strips.length });

  /* A spring cannot be a CSS transition, so the slide is sampled here — the
     pump is measuring these rects every frame either way, and the compositor
     follows them. Without one, the slide stays where CSS can do it. */
  const moveLeaf = typeof motionLeaf === 'function' ? motionLeaf('windows_move') : null;
  if (moveLeaf?.spring) {
    if (offsets.length === 0 && strips.length === 0) return;
    for (const [, el, dx, dy] of offsets) {
      el.classList.add('flipping');
      el.style.transform = `translate(${dx}px, ${dy}px)`;
    }
    /* One forced reflow, so the offset position exists before the first
       sampled frame — the same read the stylesheet path needs. */
    void document.documentElement?.offsetWidth;
    releaseStrips();
    runMotion(moveLeaf, (progress) => {
      const remaining = 1 - progress;
      for (const [id, el, dx, dy] of offsets) {
        if (!views.has(id) || el.isConnected === false) continue;
        el.style.transform = remaining <= 0
          ? ''
          : `translate(${dx * remaining}px, ${dy * remaining}px)`;
      }
    }, () => {
      let anyLive = false;
      for (const [id, el] of offsets) {
        if (views.has(id) && el.isConnected !== false) anyLive = true;
        el.style.transform = '';
        el.classList.remove('flipping');
      }
      /* One more sampling bout, so the compositor is handed the settled
         rectangle rather than the last frame of the spring. */
      if (anyLive) pumpGeometry();
    });
    return;
  }

  const moved = [];
  for (const [, el, dx, dy] of offsets) {
    el.classList.add('flipping');
    el.style.transform = `translate(${dx}px, ${dy}px)`;
    moved.push(el);
  }
  if (moved.length === 0 && strips.length === 0) return;

  /* One forced reflow for the whole batch, so the browser sees the offset
     position before the transition is re-enabled. Reading a layout property
     per element would do the same thing N times over. */
  void document.documentElement?.offsetWidth;

  for (const el of moved) {
    el.classList.remove('flipping');
    el.style.transform = '';
  }
  releaseStrips();
}

/* Land a window's in-flight flip immediately.
 *
 * A flip is a CSS transition on the transform, and until it finishes the pump
 * samples the window's moving rectangle and sends it to the compositor, which
 * resizes and moves the client to match. For a window whose fullscreen
 * handshake is in progress that is fatal — wine reads a rectangle that is not
 * the fullscreen one as the request having been refused — so a window that
 * goes fullscreen mid-slide has to arrive at once. Stopped the same way it is
 * started: the `flipping` class turns the transition off, the offset is
 * cleared, one forced reflow commits the position, and the class comes back
 * off. See flipFrom for the same trick in the other direction. */
function cancelFlip(id, report = true) {
  const view = views.get(id);
  if (!view || !view.el) return;
  view.entrance = null;
  view.el.classList.add('flipping');
  view.el.style.transform = '';
  void document.documentElement?.offsetWidth;
  view.el.classList.remove('flipping');
  /* Landing is a geometry change like any other: without this the compositor
     keeps the mid-slide rectangle until the next relayout happens to re-send
     it, which on an otherwise idle desktop is never. Callers about to run
     relayoutAll() pass report=false so they do not send the pre-fullscreen
     rectangle before the fullscreen classes have landed. */
  if (report) reportGeometry(id);
}

/* Strips that were rendered at their previous scroll position and still need
 * to be moved to their new one. */
function pendingStrips() {
  const found = [];
  for (const output of outputs.values()) {
    const strip = output.windowsEl.children[0];
    if (strip?.classList?.contains('strip')) found.push(strip);
  }
  return found;
}

function releaseStrips() {
  const targets = [];
  for (const strip of pendingStrips()) {
    const target = Number(strip.dataset.scroll);
    if (Number.isFinite(target)) {
      strip.style.transform = `translateX(${-target}px)`;
      targets.push(target);
    }
  }
  vpdbg('strip-release', { targets });
}

/* Measure every window on screen and tell the compositor where it is.
 *
 * One layout for the whole pass. Nothing in here writes to the DOM — a report
 * is a measurement and a message — so every window measured after the first is
 * answered from the same layout rather than asking for one of its own.
 *
 * Returns whether anything had moved since the last pass, which is what
 * pumpGeometry reads to decide the layout is still going. */
function reportAllGeometry() {
  let changed = false;
  beginMeasurePass();
  try {
    for (const [id, view] of views) {
      if (!view.el.hidden && reportGeometry(id)) changed = true;
    }
  } finally {
    endMeasurePass();
  }
  return changed;
}

function pumpGeometry() {
  vpdbg('pump-arm', {});
  pumpRemaining = PUMP_IDLE_FRAMES;
  /* Both counters are reset, not just the idle one: a relayout landing while a
     pump winds down joins the running loop, and a window opening mid-pump used
     to inherit whatever frames were left — often fewer than its own slide
     needed, leaving the compositor holding a rectangle from mid-flight until
     the next relayout. So the ceiling bounds one bout of sampling, and a bout
     still ends, because re-arming takes a relayout. */
  pumpArmedAt = pumpNow();
  pumpDeadline = pumpArmedAt + PUMP_MAX_MS;
  if (pumping) return;
  pumping = true;

  let frames = 0;
  const step = () => {
    if (!pumping) return;
    frames++;
    pumpLastStep = pumpNow();
    const changed = reportAllGeometry();
    const inFlight = layoutInFlight();

    pumpRemaining = (changed || inFlight) ? PUMP_IDLE_FRAMES : pumpRemaining - 1;
    /* A stalled transition is in flight for as long as the stall lasts, which
       can outlive the ordinary ceiling; give it room, but not forever — a
       animation that never ends would otherwise spin the pump for the life of
       the session. */
    if (inFlight) {
      pumpDeadline = Math.min(Math.max(pumpDeadline, pumpLastStep + 500),
        pumpArmedAt + PUMP_HARD_MAX_MS);
    }
    if (pumpRemaining > 0 && pumpLastStep < pumpDeadline) {
      requestAnimationFrame(step);
    } else {
      pumping = false;
      vpdbg('pump-stop', {
        frames, idle: pumpRemaining <= 0, inFlight,
        ms: Math.round(pumpLastStep - pumpArmedAt),
      });
      /* One last look after the ceiling, for the transition that lands just
         past it: cheap, deduplicated, and the difference between a settled
         desktop and a window drawn where it was a second ago. */
      if (inFlight) setTimeout(() => reportAllGeometry(), 250);
    }
  };
  /* The watchdog steps the pump when frames stop arriving. It reschedules
     only while a pump is running, so an idle desktop pays one timer tick per
     bout, not a permanent loop. */
  const watchdog = () => {
    if (!pumping) return;
    if (pumpNow() - pumpLastStep >= PUMP_WATCHDOG_MS) step();
    setTimeout(watchdog, PUMP_WATCHDOG_MS);
  };

  requestAnimationFrame(step);
  setTimeout(watchdog, PUMP_WATCHDOG_MS);
}

/* A gesture in progress: a window being dragged or resized by hand, or the
 * canvas being panned. All three arrive from the compositor as a stream of
 * deltas rather than as one event, and all three want the same thing.
 *
 * One relayout per frame. A mouse reporting every few milliseconds asks the
 * shell to lay the desktop out more often than the screen is drawn, and a
 * relayout is not cheap: the tree is rebuilt, every window is measured twice
 * and a layout is forced. Doing that two or three times between frames does
 * not move the window any further — only the last pass before the paint is
 * ever seen — but it does spend the time that frame needed, which is what a
 * drag that stutters is made of. The deltas accumulate in the layout's own
 * state (a rect on the plane, a floating window's x and y), so coalescing
 * loses nothing: the frame draws wherever the pointer has got to.
 *
 * Ends on the button release, which the compositor sends as `layout.drag.end`
 * — the gesture is swallowed there, so the release is not something the shell
 * could see for itself. The timer is the fallback for the gesture that ends
 * without one: a VT switch takes the pointer away and no button is ever
 * reported up. The same 120ms the dragged window's own class uses. */
const GESTURE_IDLE_MS = 120;
let gesturing = false;
let gestureTimer = null;
let relayoutFrame = false;

/* How big a tree has to be before a gesture stops laying out every frame.
 *
 * A relayout rebuilds the whole wrapper tree — every `.split`, tab button and
 * divider recreated with fresh listeners — and that is O(windows) work per
 * frame on top of the measuring the same frame needs. The rebuild is the
 * documented price of the FLIP (flipFrom below: fresh parents are what make
 * the slide work) and is nothing anybody notices at a desk's usual size.
 * Under a hand it is where dropped frames come from, because a drag relayouts
 * every frame for as long as it lasts: a drag over N windows allocates N
 * elements and listeners sixty times a second.
 *
 * So past this many windows on screen, a gesture lays out every other frame
 * instead. The deltas accumulate in the layout's own state either way (see
 * above), the frame draws wherever the pointer has got to, and the only cost
 * is that a window under a busy hand on a busy desktop follows at half the
 * frame rate rather than costing the frame a rebuild would have eaten. Small
 * trees keep the full rate — there the rebuild is cheaper than the skipped
 * frame would be.
 *
 * The real fix is to keep the wrapper elements and diff them instead of
 * rebuilding — the tab strip's stylesheet already anticipates it (see the
 * note on .tab in shell.css) — but every wrapper's stylesheet leans on the
 * rebuild today (.split transitions flex-grow, .strip its transform, .column
 * its width), so retaining them changes what animates and needs a running
 * compositor in front of it. Batching is the half that can be proved safe
 * here; the first frame of a gesture always lays out, and the end of one
 * always lays out once more (endGesture and the idle timer above). */
const GESTURE_BATCH_MIN_WINDOWS = 8;
/* Whether the next gesture frame is one to skip — armed by a frame that laid
   out, spent by the one after it. Reset at the start of every gesture. */
let gestureSkipFrame = false;

/* Whether a drag, a resize or a pan is under way. Read by relayoutAll, which
 * neither animates nor waits a frame to report geometry while one is. */
function isGesturing() {
  return gesturing;
}

/* The button came up: the compositor says so on the release that ends the
 * gesture it has been swallowing. The timer above is the fallback for a
 * gesture that ends without one — a VT switch takes the pointer away and no
 * release is ever reported. */
function endGesture(redraw = false) {
  if (gesturing) {
    gesturing = false;
    clearTimeout(gestureTimer);
    gestureTimer = null;
    redraw = true;
  }
  if (redraw) relayoutAll();
}

/* One relayout for this frame, however many deltas arrive before it — and on
 * a large tree, one relayout for every other frame. See
 * GESTURE_BATCH_MIN_WINDOWS for why the rate drops and why it is safe. */
function gestureRelayout() {
  /* A new gesture's first frame always lays out: the skip below is pacing
     within a gesture, never a delay before one starts. */
  if (!gesturing) gestureSkipFrame = false;
  gesturing = true;
  clearTimeout(gestureTimer);
  gestureTimer = setTimeout(() => {
    gesturing = false;
    /* Once more with the ordinary rules, now that the hand has stopped. The
       layout is already where it belongs, so nothing moves — what this
       restores is the animation and the FLIP for whatever happens next. */
    relayoutAll();
  }, GESTURE_IDLE_MS);

  if (relayoutFrame) return;
  relayoutFrame = true;
  requestAnimationFrame(() => {
    relayoutFrame = false;
    if (renderedIds.size >= GESTURE_BATCH_MIN_WINDOWS && gestureSkipFrame) {
      /* Skip this frame; whatever this gesture's next delta asks for takes
         the one after, and a gesture whose deltas have stopped is ended by
         the timer above, which lays out on its own. */
      gestureSkipFrame = false;
      return;
    }
    gestureSkipFrame = !gestureSkipFrame;
    relayoutAll();
  });
}

/* Whether the user has asked for less motion. Checked at the point of use so
 * changing the setting takes effect without a reload.
 *
 * Two ways to ask, and they are the same question: the system's setting, and
 * the config file's `motion.enabled` — see applyMotion in motion.js, which
 * owns the flag. A session where the browser cannot read the system setting
 * (a kiosk with a fixed user agent) still gets the config's answer. */
let motionEnabled = true;

function reducedMotion() {
  if (!motionEnabled) return true;
  return typeof matchMedia === 'function' &&
    matchMedia('(prefers-reduced-motion: reduce)').matches;
}

/* Bring a newly visible window on screen, in the style its motion category
 * names.
 *
 * This one cannot be CSS. The frame is the shell's, but the window's contents
 * are a surface the compositor draws, and no style here touches it — so the
 * opacity is tweened in JS and sent over IPC, where the compositor applies it
 * to the surface itself. A style that moves the window (slide, slidefade,
 * gnomed) or scales it (popin, zoom) moves the retained element and reports
 * its rectangle every frame: the compositor follows the measured rect and the
 * reported scale, which is the same channel a flip and the overview use.
 *
 * `category` is which leaf of the motion tree the entrance belongs to:
 * `windows_in` for a window that just opened, `workspaces` for one arriving
 * with a workspace switch. The two are separate leaves because they are
 * separate animations in Hyprland, and a desk that wants popin windows does
 * not necessarily want a slide on every workspace change.
 *
 * Returns whether a tween was actually started, which is what lets a caller
 * that also has an opinion about this window's opacity — solar, whose tiers
 * rest well below 1 — leave a fade in progress alone rather than talking over
 * it. */
function fadeIn(id, category = 'windows_in') {
  const view = views.get(id);
  if (!view) return false;
  /* Where the fade stops. Usually opaque, but the solar layout rests its cold
     windows well below that — and a fade that always ended at 1 would bring
     every one of them up bright and leave it bright until something else
     caused a relayout, which is a window that looks focused and is not. */
  const rawResting = typeof solarRestingOpacity === 'function'
    ? solarRestingOpacity(id) : 1;
  const resting = Number.isFinite(rawResting)
    ? Math.max(0, Math.min(1, rawResting)) : 1;
  /* A `workspaces` entrance is a switch's animation, and a relayout that is
     not a switch — coming back from the overview, showing a special — arrives
     the same way but has no direction and no workspace to slide. Those keep
     the opening window's leaf, unless the workspace names an animation of its
     own: that is a statement about the workspace's switch, not about this
     relayout, and it wins. */
  const workspaceStyle = category === 'workspaces'
    && typeof workspaceAnimation === 'function'
    ? workspaceAnimation(workspaceOf(id)) : null;
  if (category === 'workspaces' && workspaceStyle === null
      && arrivalDirections.size === 0) {
    category = 'windows_in';
  }
  const leaf = typeof motionLeaf === 'function' ? motionLeaf(category) : null;
  /* One entrance per window at a time: a switch asks twice — once from the
     visibility pass and once from the arrival pass that knows what a switch
     is — and two tweens fighting over one opacity is a fade that stutters. */
  if (view.entranceTween) {
    vpdbg('fade-busy', { id, category });
    return false;
  }

  /* A rule can take the animation off one window — Hyprland's `animation`
     effect — and it gets the reduced-motion answer: no journey, but it still
     arrives. So does a category configured off. */
  const snap = () => {
    if (views.get(id) !== view) return;
    if (resting !== 1) send({ type: 'view.opacity', id, opacity: resting });
    if (view.entrance) {
      view.entrance = null;
      view.el.style.transform = '';
      reportGeometry(id);
    }
  };
  if (reducedMotion() || view.noAnimation || leaf?.enabled === false) {
    view.entranceTween = false;
    snap();
    return false;
  }

  const style = workspaceStyle ?? leaf?.style ?? 'fade';
  /* `slide` is the one style with no fade: Hyprland slides the window in at
     full brightness. Every other style fades, and `slidefade` is both. */
  const fades = style !== 'slide';
  send({ type: 'view.opacity', id, opacity: fades ? 0 : resting });

  const move = isFullscreen(id) ? null : entranceTransform(view, style, category);
  if (move) view.entrance = { x: move.x, y: move.y, scale: move.scale };

  const token = (view.entranceToken ?? 0) + 1;
  view.entranceToken = token;
  view.entranceTween = true;
  const started = runMotion(leaf, (progress) => {
    /* A view destroyed or re-started mid-tween must never emit stale IPC. */
    if (views.get(id) !== view || view.entranceToken !== token) return;
    if (fades) {
      const opacity = Math.max(0, Math.min(1, resting * progress));
      if (Number.isFinite(opacity)) send({ type: 'view.opacity', id, opacity });
    }
    if (!move) return;
    if (isFullscreen(id)) {
      if (view.entrance) {
        view.entrance = null;
        view.el.style.transform = '';
      }
      return;
    }
    const left = move.x * (1 - progress);
    const top = move.y * (1 - progress);
    const scale = 1 + (move.scale - 1) * (1 - progress);
    view.entrance = { x: left, y: top, scale };
    view.el.style.transform = transformOf(left, top, scale);
    reportGeometry(id);
  }, () => {
    if (views.get(id) !== view || view.entranceToken !== token) return;
    view.entranceTween = false;
    if (fades) send({ type: 'view.opacity', id, opacity: resting });
    if (!move) return;
    view.entrance = null;
    view.el.style.transform = '';
    reportGeometry(id);
  });

  vpdbg('fade', { id, category, style, move, started, resting });

  /* The window was just told to be invisible. If no tween is going to bring it
     back up — a shell whose tween engine did not load is the way that happens
     — this has to, or the fade that never started is a window that never
     appears. */
  if (!started) {
    view.entranceTween = false;
    snap();
  }
  return started;
}

/* Where an entrance starts from, by style: the offset and scale it arrives
 * from, with the final state at zero offset and scale 1.
 *
 * `slide` comes in from the side of its own monitor it is nearer to; a
 * workspace arrival comes in from the side the workspace was switched to, so
 * the whole workspace slides as one. `slidefade` is a shorter version of the
 * same slide, and `gnomed` rises from below. */
function entranceTransform(view, style, category) {
  if (!view || !view.el) return null;
  if (style === 'popin') return { x: 0, y: 0, scale: 0.85 };
  if (style === 'zoom') return { x: 0, y: 0, scale: 1.15 };
  if (style === 'gnomed') return { x: 0, y: 24, scale: 1 };
  if (style !== 'slide' && style !== 'slidefade') return null;

  const workspace = workspaceOf(view.id);
  const outputName = hostOfWorkspace(workspace) ?? activeOutputName();
  const output = outputs.get(outputName);
  const area = output ? output.windowsEl.getBoundingClientRect() : null;
  if (!area || area.width <= 0) return null;

  let direction = 0;
  if (category === 'workspaces') {
    direction = arrivalDirections.get(outputName) ?? 0;
  } else {
    const rect = view.el.getBoundingClientRect();
    direction = rect.left + rect.width / 2 < area.left + area.width / 2 ? -1 : 1;
  }
  if (direction === 0) return null;

  /* Full width for a slide — the window really comes from off the edge — and
     a shorter one for slidefade, which is a slide and a fade together rather
     than a journey across the screen. */
  const distance = style === 'slide' ? area.width : area.width * 0.12;
  return { x: direction * distance, y: 0, scale: 1 };
}

function transformOf(x, y, scale) {
  const parts = [];
  if (x !== 0 || y !== 0) {
    parts.push(`translate(${x.toFixed(2)}px, ${y.toFixed(2)}px)`);
  }
  if (scale !== 1) parts.push(`scale(${scale.toFixed(4)})`);
  return parts.join(' ');
}

/* Fade in every window a relayout has just brought on screen.
 *
 * Switching workspace replaced one set of windows with another between two
 * frames: the departing ones vanished and the arriving ones were simply there,
 * which is the one moment on this desktop where nothing moves and everything
 * changes.
 *
 * Only the arrivals are faded. Fading the departures out would mean keeping
 * them rendered after the workspace stopped being the one on screen, and two
 * workspaces' windows visible at once is a worse thing to look at than a
 * switch that is merely quick — the same reason the tabbed containers do not
 * animate their switch either.
 *
 * `before` is the set of windows that were on screen; anything rendered now
 * and missing from it has just arrived. Taking the difference rather than
 * fading everything matters on a switch between two workspaces that share a
 * window, which stays put and should not blink. */
function fadeInArrivals(before) {
  if (reducedMotion()) return;
  for (const id of renderedIds) {
    if (!before.has(id)) fadeIn(id, 'workspaces');
  }
}

/* How long the class below is left on. It only has to outlast the animation
 * shell.css runs off it: once that has finished the element is already showing
 * its resting style, so removing the class late changes nothing on screen and
 * removing it early would cut the animation off. Generous on purpose, because
 * the duration on the CSS side comes from a custom property a theme can
 * change and this number cannot follow it. */
const FLARE_MS = 400;

/* The focus ring arriving, rather than appearing.
 *
 * Driven from here and not from `.window.focused` in the stylesheet, and that
 * is the whole point of it being in JavaScript: relayoutAll() re-renders the
 * tree, a divider drag runs one per mousemove, and an animation hung on a
 * state restarts every time its element is rendered again. Attached to the
 * moment focus actually moves, it runs once per focus change and nothing else
 * can trigger it.
 *
 * It animates a one-pixel outline and nothing else. No rect changes, so
 * nothing is remeasured and the compositor is told nothing at all. */
function flareFocus(el) {
  if (reducedMotion()) return;
  /* Only when it is already running, which is alt-tabbing back and forth
     inside the duration: adding a class an element already has is not a
     change, so without this the second flare would not happen. The reflow is
     what makes the removal take effect before the class goes back on, and it
     is guarded because forcing a layout on every focus change to cover a case
     that is usually not true is a poor trade — flipFrom already forces one per
     relayout and does not need a second. */
  if (el.classList.contains('focus-flare')) {
    el.classList.remove('focus-flare');
    void el.offsetWidth;
  }
  el.classList.add('focus-flare');
  setTimeout(() => el.classList.remove('focus-flare'), FLARE_MS);
}

function sameBox(a, b) {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.x === b.x && a.y === b.y &&
    a.width === b.width && a.height === b.height;
}

const resizeObserver = new ResizeObserver((entries) => {
  beginMeasurePass();
  try {
    for (const entry of entries) {
      const id = Number(entry?.target?.dataset?.viewId);
      if (Number.isFinite(id) && views.has(id)) reportGeometry(id);
    }
  } finally {
    endMeasurePass();
  }
});

function layoutContext(output = null, root = null, plan = null) {
  const workspace = output?.workspace ?? null;
  return {
    output,
    root,
    plan,
    views,
    workspaces,
    outputs,
    renderedIds,
    focusedId,
    workspace,
    /* The layout's own options for this workspace, from its `layout_opts`
       rule — the hook Hyprland gives a layout plugin, here given to this
       workspace's layout, built-in or extension. */
    opts: workspaceLayoutOpts(workspace),
    helpers: {
      renderTree,
      renderStrip,
      idsOf,
      dynamicOrder,
      isFloating,
      isFullscreen,
      isMinimized,
      edgeGapPx,
      measureOf,
      markRendered(id) { renderedIds.add(id); },
    },
  };
}

registerBuiltinLayout('tiling', {
  clear() {},
  render({ root }) { return root ? renderTree(root) : null; },
});
registerBuiltinLayout('scrolling', {
  clear() {},
  render({ root, output }) { return root ? renderStrip(root, output) : null; },
});
registerBuiltinLayout('solar', {
  clear: clearSolarState,
  prepare: planSolar,
  render({ output, plan }) { return renderSolar(plan?.get(output.name) ?? [], output); },
  content({ output, plan }) { return plan?.get(output.name)?.length ?? 0; },
  after({ faded }) { settleSolarOpacity(faded); },
});
registerBuiltinLayout('matrix', {
  clear: clearMatrixState,
  prepare: planMatrix,
  render({ output, plan }) { return renderMatrix(plan?.get(output.name) ?? [], output); },
});
registerBuiltinLayout('canvas', {
  clear: clearCanvasState,
  prepare: planCanvas,
  render({ output, plan }) { return renderCanvas(plan?.get(output.name) ?? [], output); },
  absorbsFloating: true,
});

/* Which workspace each output was showing at the last relayout, and which way
   the one it shows now came from. An arrival animation needs to know a switch
   happened at all; a slide needs to know which side to come in from. */
const lastWorkspacesByOutput = new Map();
let arrivalDirections = new Map();

function prepareLayoutPlans(modesInUse) {
  for (const [name, descriptor] of layoutRegistry) {
    if (overviewActive || !modesInUse.has(name) || descriptor.builtin) {
      descriptor.clear(layoutContext());
    }
  }
  const layoutPlans = new Map();
  if (!overviewActive) {
    for (const mode of modesInUse) {
      const descriptor = layoutRegistry.get(mode) ?? layoutRegistry.get('tiling');
      if (typeof descriptor.prepare === 'function') {
        layoutPlans.set(mode, descriptor.prepare(layoutContext()));
      }
    }
  }
  return layoutPlans;
}

/* Where everything was, before the tree is thrown away and rebuilt.
 * Not while a gesture is running: a window under the hand is not animated
 * from where it was a delta ago, so measuring would force a layout per
 * window per frame for a slide nothing is going to play. */
function captureFlipSnapshot() {
  const before = new Map();
  if (!isGesturing()) {
    for (const [id, view] of views) {
      if (!view.el.hidden) before.set(id, view.el.getBoundingClientRect());
    }
  }
  return before;
}

/* Which outputs changed workspace since the last relayout, and which way
 * the new one came from: higher numbers slide in from the right, lower from
 * the left, which is the order a workspace strip implies. A relayout that
 * is not a switch leaves the map empty and nothing slides. */
function updateArrivalDirections() {
  const directions = new Map();
  for (const [name, output] of outputs) {
    const previous = lastWorkspacesByOutput.get(name);
    if (previous !== undefined && previous !== output.workspace) {
      directions.set(name, output.workspace > previous ? 1 : -1);
    }
    lastWorkspacesByOutput.set(name, output.workspace);
  }
  arrivalDirections = directions;
}

/* Floating windows are positioned rather than laid out, so they are appended
 * after the tree and take their rect from their own record. Skipped during
 * overview (thumbnails place their own) and on layouts that absorb floating
 * windows (canvas places every window on its plane). */
function placeFloatingWindows(output, descriptor) {
  if (overviewActive || descriptor.absorbsFloating) return;
  for (const [id, floating, view] of floatingEntries()) {
    if (floating.workspace !== output.workspace || isMinimized(id)) continue;
    view.el.classList.add('floating');
    output.windowsEl.append(view.el);
    renderedIds.add(id);
    if (isFullscreen(id) || isMaximized(id)) continue; // covering state wins
    Object.assign(view.el.style, {
      left: `${floating.x}px`,
      top: `${floating.y}px`,
      width: `${floating.width}px`,
      height: `${floating.height}px`,
      maxWidth: '',
      maxHeight: '',
      minWidth: view.minWidth > 0 ? `${view.minWidth}px` : '',
      minHeight: view.minHeight > 0 ? `${view.minHeight}px` : '',
      flexGrow: '',
    });
  }
}

/* Scratchpads and pinned windows are output-owned overlays, not members of
 * the numbered workspace or any layout model. */
function placeSpecialWindows(name, output) {
  if (overviewActive) return;
  for (const [id, floating, view] of specialEntries()) {
    if (view.specialOutput !== name || view.specialHidden) continue;
    view.canvas = null;
    view.el.classList.remove('plane', 'front');
    view.el.classList.add('floating');
    output.windowsEl.append(view.el);
    renderedIds.add(id);
    Object.assign(view.el.style, {
      left: `${floating.x}px`, top: `${floating.y}px`,
      width: `${floating.width}px`, height: `${floating.height}px`,
      minWidth: view.minWidth > 0 ? `${view.minWidth}px` : '',
      minHeight: view.minHeight > 0 ? `${view.minHeight}px` : '',
      flexGrow: '',
    });
  }
}

function renderOutputLayout(name, output, descriptor, layoutPlans, assignment) {
  const root = workspaces.get(output.workspace);
  const mode = layoutModeOf(output.workspace);
  const workspaceGaps = workspaceRule(output.workspace).gaps ?? {};
  for (const [field, property] of [['inner', '--gap'], ['outer', '--gap-outer']]) {
    if (Number.isFinite(workspaceGaps[field])) {
      output.windowsEl.style.setProperty(property, `${workspaceGaps[field]}px`);
    } else {
      output.windowsEl.style.removeProperty(property);
    }
  }
  renderingWorkspace = output.workspace;
  /* Only one output shows the overview: a window element exists once in the
     DOM, so two grids would fight over the same windows and the second would
     simply steal them. The others go blank for the duration. */
  const rendered = overviewActive
    ? renderOverview(output, assignment.get(name) ?? [])
    : descriptor.render(layoutContext(output, root, layoutPlans.get(mode) ?? null));
  renderingWorkspace = null;

  output.windowsEl.replaceChildren();
  for (const layoutName of layoutRegistry.keys()) {
    output.windowsEl.classList.toggle(layoutName, layoutName === mode);
  }
  /* Everything this output draws follows the hand directly while a gesture
     is running (canvas pan, divider resize neighbour). */
  output.windowsEl.classList.toggle('gesture', isGesturing());
  /* Smart gaps: a lone window on the workspace drops the inner gap, matching
     what edgeGapPx() computes so drawn and measured edges stay aligned. */
  output.windowsEl.classList.toggle('smart-single',
    (workspaceRule(output.workspace).gaps?.smart ?? gapsSmart)
      && singleWindowOn(output.workspace));
  /* Smart radius: the same lone window drawn square; off in overview where
     windows are thumbnails. */
  output.windowsEl.classList.toggle('smart-square',
    !overviewActive && smartRadius() && singleWindowOn(output.workspace));
  if (rendered) output.windowsEl.append(rendered);

  placeFloatingWindows(output, descriptor);

  /* Keep a maximized tiled window out of layout-specific transformed
     containers. A scrolling strip or canvas plane would otherwise become
     its containing block and maximize only inside the translated content. */
  const maximizedId = maximizedOn(output.workspace);
  if (!overviewActive && maximizedId !== null && !isFullscreen(maximizedId)
      && !isMinimized(maximizedId)) {
    const view = views.get(maximizedId);
    if (view) {
      output.windowsEl.append(view.el);
      renderedIds.add(maximizedId);
    }
  }

  placeSpecialWindows(name, output);

  /* A monitor holding another workspace's Lagrange field has nothing of its
     own on it and is not empty, so the placeholder is answered by what was
     drawn rather than by whose workspace it was. */
  const layoutContent = typeof descriptor.content === 'function'
    ? descriptor.content(layoutContext(output, root, layoutPlans.get(mode) ?? null)) : 0;
  const specialContent = [...specialEntries()].some(([id, , view]) =>
    view.specialOutput === name && !view.specialHidden && renderedIds.has(id));
  output.emptyEl.hidden = idsOf(output.workspace).length > 0
    || layoutContent > 0 || specialContent;
}

/* A fullscreen window covers the whole output, bar included. Under 'auto' the
 * bar is hidden except while Mod4 is held (per-output toggle wins), and game
 * mode hides it outright. Reveal is tracked as an edge (`output.barShown`)
 * because display:none has no CSS transition start state. Floating auto bars
 * are lifted as a blurred shell overlay so they draw above clients and take
 * clicks. */
function syncOutputBar(name, output, fullscreenHere) {
  output.el.classList.toggle('overview-active', overviewActive);
  output.el.classList.toggle('has-fullscreen',
    fullscreenHere && !overviewActive);
  const hidden = (typeof gameMode !== 'undefined' && gameMode)
    || (barMode === 'auto'
      ? (output.barHidden && !logoHeld)
      : output.barHidden);
  const onScreen = !hidden && !(fullscreenHere && !overviewActive);
  const revealed = onScreen && !output.barShown;
  output.barShown = onScreen;
  output.el.classList.toggle('bar-hidden', hidden);
  if (revealed) animateBarIn(output);
  if (!onScreen) closeCalendarOff(output);
  if (fullscreenHere) suppressNotificationPopups(output);
  output.el.classList.toggle('bar-auto', barMode === 'auto');
  const barFloats = barMode === 'auto' && onScreen;
  setOverlay(`bar:${name}`, barFloats ? output.barEl : null,
    { blur: barFloats && barBlur });
  renderBar(name);
  if (revealed) onBarReveal();
}

/* Reconcile per-view DOM visibility, compositor visibility retractions,
 * entrance fades, focus flare, and state classes against `renderedIds`.
 * Returns the set of view IDs on which a fade was just started so post-layout
 * opacity passes (solar) do not talk over the tween. */
function syncViewsState(shown) {
  const faded = new Set();

  for (const [id, view] of views) {
    const workspace = workspaceOf(id);
    const visible = view.special
      ? (!overviewActive && renderedIds.has(id))
      : (overviewActive
        ? renderedIds.has(id)
        : (workspace !== null && shown.has(workspace) && renderedIds.has(id)));

    const wasVisible = !view.el.hidden;
    view.el.hidden = !visible;
    if (visible && !wasVisible && fadeIn(id, 'workspaces')) faded.add(id);
    if (!visible && view.box !== null) {
      view.box = null;
      send({ type: 'view.visible', id, visible: false });
      vpdbg('visible', { id, visible: false, why: 'off-screen' });
    }
    /* Before the class is set, so this reads the previous frame's answer: the
       flare belongs to focus moving, not to the window being re-rendered while
       it happens to hold focus. */
    if (id === focusedId && !view.el.classList.contains('focused')) {
      flareFocus(view.el);
    }
    view.el.classList.toggle('focused', id === focusedId);
    view.el.classList.toggle('selected', selectedIds.has(id));
    view.el.classList.toggle('fullscreen', isFullscreen(id));
    view.el.classList.toggle('maximized', isMaximized(id) && !isFullscreen(id));
    view.el.classList.toggle('minimized', isMinimized(id));
  }

  return faded;
}

function relayoutAll() {
  /* The overview is a grid of the outputs. With none left there is nothing to
     draw it on and the assignment below would divide by zero; clear it and
     tell the compositor, or input stays routed to a shell page that is gone. */
  if (outputs.size === 0 && overviewActive) {
    overviewActive = false;
    clearOverviewState();
    send({ type: 'shell.overview', active: false });
  }

  syncGestureCapture();
  arrangeAll();

  const modesInUse = new Set([...outputs.values()].map(
    (output) => layoutModeOf(output.workspace)));
  const layoutPlans = prepareLayoutPlans(modesInUse);
  const before = captureFlipSnapshot();

  /* workspace -> output showing it. A workspace appears at most once. */
  const shown = new Map();
  for (const [name, output] of outputs) shown.set(output.workspace, name);
  updateArrivalDirections();

  /* Render first, then decide what is visible. */
  renderedIds = new Set();
  if (typeof resetGroupElements === 'function') resetGroupElements();
  if (overviewActive) clearOverviewState();
  const assignment = overviewActive ? overviewAssignment() : null;

  for (const [name, output] of outputs) {
    const mode = layoutModeOf(output.workspace);
    const descriptor = layoutRegistry.get(mode) ?? layoutRegistry.get('tiling');
    renderOutputLayout(name, output, descriptor, layoutPlans, assignment);
    syncOutputBar(name, output, fullscreenOn(output.workspace) !== null);
  }

  const faded = syncViewsState(shown);

  /* Post-layout hooks (e.g. solar resting opacities) run after visibility and
     entrance fades settle so resting values do not flash before a fade. */
  for (const mode of modesInUse) {
    const descriptor = layoutRegistry.get(mode) ?? layoutRegistry.get('tiling');
    descriptor.after?.({ ...layoutContext(null, null, layoutPlans.get(mode) ?? null), faded });
  }

  if (isGesturing()) releaseStrips();
  else flipFrom(before);

  publishWorkspaces();

  /* Under the hand, measure immediately rather than waiting a frame. */
  if (isGesturing()) reportAllGeometry();
  pumpGeometry();

  if (outputs.size === 0) {
    armClockTick();
    armWeatherRefresh();
  }

  if (typeof notifyShellExtensionsState === 'function') {
    notifyShellExtensionsState();
  }
}

/* Claim only what the active layout can consume. Repeated relayouts are the
 * common case, so the whole-list request leaves only when that answer changes. */
function syncGestureCapture() {
  const output = outputs.get(activeOutputName());
  const mode = layoutModeOf(output?.workspace ?? activeWorkspace());
  const gestures = mode === 'scrolling'
    ? [{ kind: 'swipe', fingers: 3 }]
    : mode === 'canvas' ? [{ kind: 'pinch', fingers: 2 }] : [];
  const declaration = JSON.stringify(gestures);
  if (declaration === gestureCaptureDeclaration) return;
  gestureCaptureDeclaration = declaration;
  send({ type: 'gesture.capture', gestures });
}
