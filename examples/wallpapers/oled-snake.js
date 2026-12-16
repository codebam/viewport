/* SPDX-License-Identifier: MIT
 *
 * OLED-safe wallpaper extension: a pixel snake that roams the output and
 * bounces off its edges. Shape #7 ("hollow rings / LED-matrix serpent"):
 * every body cell is a hollow 1-2px outlined square with a black interior
 * (only the perimeter emits), the head is a single solid bright square, and
 * the ground is true black.
 *
 * Enable it in the config file:
 *
 *   {
 *     "wallpaper_extensions": { "oled-snake": "oled-snake.js" },
 *     "wallpaper_extension": "oled-snake",
 *     "wallpaper_options": {
 *       "palette": "dragon",
 *       "speed": 1,
 *       "length": 24,
 *       "cell": 14,
 *       "intensity": 1
 *     }
 *   }
 *
 * The path resolves beside the config file. `wallpaper_options` is passed
 * through untouched, every key is optional, and unknown values fall back to
 * the defaults below. The OLED drive-budget guard (`wallpaper_oled_guard`:
 * "warn" default, "refuse", or "off") and the budgets themselves
 * (`OLED_BUDGETS`, `OLED_SAMPLE_MAX`) live in `data/shell/panel.js`. Select it
 * per output in the `outputs` block like any wallpaper extension; each
 * output's element, stylesheet, class and animation state are namespaced by
 * `root.dataset.output || 'page'`.
 *
 * Options (declared in `options:` for the settings panel):
 *   palette   "dragon" (default), "orchid", "ice", "ember", "mono"
 *   speed     motion speed multiplier, 0.1..4 (default 1)
 *   length    total snake cells including the head, 6..48 (default 24)
 *   cell      grid cell in px, 6..28 (default 14)
 *   intensity 0..1 overall brightness (default 1)
 *
 * OLED drive-budget arithmetic (`data/shell/panel.js`: apl < 8% mean linear
 * drive, drive50 < 0.8% of pixels over half linear drive, max <= 0.95 sRGB,
 * over25 < 62% of pixels over 25% grey; sampling caps the long side at 1024):
 *
 *   - Linear vs sRGB matters: panel.js linearises each pixel with
 *     srgbToLinear() before measuring drive (sRGB 0.5 is linear 0.214), while
 *     `max` and `over25` read sRGB values. The 0.847 sRGB channel ceiling is
 *     ~0.69 linear in that channel, and the head's luminance-weighted linear
 *     drive peaks at ~0.56 over the palettes' hue drift; a pixel passes half
 *     drive only around 0.74 sRGB grey.
 *   - The ground is true black (#000), and nothing burns in place. The snake
 *     steps at least one cell every 100ms at default speed and the hue drifts
 *     on incommensurate 67s and 43s periods.
 *   - Body cells are hollow outlines; only the border emits. A 14px cell with a
 *     1px border has 14*14 - 12*12 = 196 - 144 = 52 lit px. At worst-case
 *     length 48 cells = 1 head + 47 body cells, the body is at most
 *     47 * 52 = 2444 lit px (the largest 0.9-cell outline is 13*13 - 11*11 =
 *     48 px, so this is conservative). Five extra trail cells are hollow and
 *     dim (opacity <= 0.18), at most 5 * (7*7 - 5*5) = 120 lit px. The only
 *     solid bright cell is the head: 14*14 = 196 px, with every colour peak
 *     held <= 0.85 sRGB (palette HSL peaks are <= 0.832 and each RGB channel is
 *     clamped to 216/255 = 0.847).
 *   - Worst-case lit pixels at the default 14px cell: 2444 + 196 + 120 = 2760.
 *     On a 3840x2160 output that is 2760 / 8,294,400 = 0.033% of the frame.
 *     The 1024-long-side sample is 1024x576 = 589,824 px, so 2760 / 589,824 =
 *     0.47%, still far below drive50 (0.8%) and over25 (62%).
 *   - Half linear drive: the palettes' peak luminance-weighted linear drive is
 *     ~0.56 (ember at the top of its hue drift; ice ~0.54, the rest lower).
 *     The head runs it at full opacity; a body outline multiplies it by its
 *     opacity, so the 0.95-opacity neck outline can reach ~0.53 and the first
 *     few rings (opacity >= ~0.90, at most 4 of 47) can also cross 0.5 at the
 *     worst moment of the drift, while everything behind them is dimmer.
 *     Count all of them: at the default 14px cell the head (196 px) plus four
 *     0.9-cell rings (4 * (13*13 - 11*11) = 192 px) is 388 px = 0.0047% of 4K
 *     (388 / 589,824 = 0.066% of the 1024x576 sample), far below drive50's
 *     0.8%. At the 28px-cell maximum the head (784 px) plus four 2px-border
 *     25px rings (4 * (25*25 - 21*21) = 736 px) is 1,520 px = 0.018% of 4K
 *     (0.26% of the sample), still under 0.8% — and the drift has to be at
 *     its hue peak with those rings at the neck at that instant.
 *   - Even if every lit pixel ran at 0.7 linear drive (an over-estimate: body
 *     outlines are dim and most pixels are black), mean linear drive would be
 *     2760 * 0.7 / 8,294,400 = 0.023% of 4K (0.33% of the 1024x576 sample),
 *     far below apl's 8%. Worst-case over25 counts all 2760 lit px = 0.033%
 *     (0.47% sampled), far below 62%.
 *   - At the maximum 28px cell and length 48 a 2px-border ring is at most
 *     25*25 - 21*21 = 184 px, so 47 * 184 + 28*28 = 9,432 lit px plus
 *     5 * (14*14 - 10*10) = 480 trail px = 9,912 px: 0.12% of 4K and 1.68% of
 *     the 1024x576 sample. Even a 0.7-linear every-pixel over-estimate gives
 *     1.18% mean drive (under apl's 8%), and the head plus four worst-case
 *     neck rings is 1,520 / 589,824 = 0.26% of the sample (under drive50's
 *     0.8%).
 *
 * Motion: the head steps one grid cell at a time in a diagonal direction at
 * constant speed (140 px/s per axis at speed 1), reflects the offending
 * direction component at every screen edge, and takes an occasional 90-degree
 * turn every 6-10 s from a small deterministic PRNG seeded by the output name.
 * Updates are time-based through requestAnimationFrame, capped to ~30 fps;
 * all DOM nodes are created once in apply() and reused (only transform,
 * opacity and one inherited colour change per frame/tick). Work is skipped
 * while the page is hidden. `prefers-reduced-motion: reduce` holds one dimmed
 * (35% opacity) static frame with no rAF loop.
 */
(() => {
  'use strict';

  const TRAIL_CELLS = 5;
  const BASE_SPEED_PX = 140;
  const FRAME_MS = 33;
  const COLOR_REFRESH_SEC = 0.25;
  const REDUCED_DIM = 0.35;
  const MAX_STEPS_PER_FRAME = 16;
  const MAX_FRAME_DELTA_MS = 200;

  const PALETTES = {
    dragon: { hue: 140, sat: 0.30, light: 0.62 },
    orchid: { hue: 305, sat: 0.35, light: 0.66 },
    ice: { hue: 205, sat: 0.40, light: 0.68 },
    ember: { hue: 24, sat: 0.60, light: 0.58 },
    mono: { hue: 0, sat: 0.00, light: 0.68 },
  };

  const states = new WeakMap();

  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const finiteOr = (v, fallback) => (typeof v === 'number' && Number.isFinite(v) ? v : fallback);

  function hashString(text) {
    let h = 2166136261;
    for (let i = 0; i < text.length; i++) {
      h ^= text.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    return h >>> 0;
  }

  function makeRandom(seed) {
    let s = (seed >>> 0) || 1;
    return () => {
      s = (Math.imul(s, 1664525) + 1013904223) >>> 0;
      return s / 4294967296;
    };
  }

  /* HSL to sRGB, clamped to 216/255 (0.847) per channel. Every palette's
   * HSL maximum (l + s * min(l, 1 - l)) is <= 0.832, so the clamp is a hard
   * guarantee for future palette edits and keeps the head under the 0.85 sRGB
   * ceiling even after rounding. */
  function hslToRgb(h, s, l) {
    const a = s * Math.min(l, 1 - l);
    const channel = (n) => {
      const k = (n + h * 12) % 12;
      const c = l - a * Math.max(-1, Math.min(k - 3, 9 - k, 1));
      return Math.max(0, Math.min(216, Math.round(c * 255)));
    };
    return [channel(0), channel(8), channel(4)];
  }

  function paletteColor(palette, elapsedSec, phase) {
    let hue = palette.hue;
    if (palette.sat > 0) {
      hue += 22 * Math.sin((2 * Math.PI * elapsedSec) / 67 + phase)
        + 8 * Math.sin((2 * Math.PI * elapsedSec) / 43 + phase * 1.7);
    }
    hue = ((hue % 360) + 360) % 360;
    const [r, g, b] = hslToRgb(hue / 360, palette.sat, palette.light);
    return `rgb(${r}, ${g}, ${b})`;
  }

  function measureViewport(root) {
    let w = 0;
    let h = 0;
    if (root) {
      w = Number(root.clientWidth) || 0;
      h = Number(root.clientHeight) || 0;
      if ((!w || !h) && typeof root.getBoundingClientRect === 'function') {
        const rect = root.getBoundingClientRect();
        if (rect) {
          w = w || Number(rect.width) || 0;
          h = h || Number(rect.height) || 0;
        }
      }
    }
    if ((!w || !h) && typeof window !== 'undefined') {
      w = w || Number(window.innerWidth) || 0;
      h = h || Number(window.innerHeight) || 0;
    }
    return { w: Math.max(1, Math.round(w || 1)), h: Math.max(1, Math.round(h || 1)) };
  }

  /* One grid step with a reflection at each edge; the direction component is
   * flipped before moving so a bounce keeps constant speed (no stall frame).
   * Degenerate viewports (smaller than one cell) clamp at zero and let the
   * direction alternate harmlessly. */
  function stepGrid(state) {
    let nx = state.gx + state.dx;
    let ny = state.gy + state.dy;
    if (nx < 0) {
      state.dx = 1;
      nx = state.gx + state.dx;
    } else if (nx > state.maxGx) {
      state.dx = -1;
      nx = state.gx + state.dx;
    }
    if (ny < 0) {
      state.dy = 1;
      ny = state.gy + state.dy;
    } else if (ny > state.maxGy) {
      state.dy = -1;
      ny = state.gy + state.dy;
    }
    if (nx < 0) nx = 0;
    else if (nx > state.maxGx) nx = state.maxGx;
    if (ny < 0) ny = 0;
    else if (ny > state.maxGy) ny = state.maxGy;
    state.gx = nx;
    state.gy = ny;
  }

  function advanceHead(state) {
    stepGrid(state);
    state.segments.unshift({ x: state.gx, y: state.gy });
    const maxSegments = state.length + TRAIL_CELLS;
    if (state.segments.length > maxSegments) state.segments.length = maxSegments;
  }

  function seedSegments(state) {
    state.gx = Math.floor(state.maxGx / 2);
    state.gy = Math.floor(state.maxGy / 2);
    state.dx = 1;
    state.dy = 1;
    state.segments = [];
    for (let i = 0; i < state.length; i++) {
      if (i > 0) stepGrid(state);
      state.segments.unshift({ x: state.gx, y: state.gy });
    }
  }

  function setTransform(el, x, y) {
    el.style.transform = `translate3d(${x}px, ${y}px, 0)`;
  }

  function opacityText(value) {
    return clamp(value, 0, 1).toFixed(3);
  }

  function applyColor(state) {
    state.color = paletteColor(state.palette, state.elapsed, state.colorPhase);
    state.wrap.style.color = state.color;
  }

  /* Position every pooled element from the history; the pool never grows or
   * shrinks after apply(). Head and body share the wrap's currentColor (which
   * drifts hue); only opacity and transforms change per tick. */
  function render(state) {
    const cell = state.cell;
    const gain = state.intensity * (state.reduced ? REDUCED_DIM : 1);
    const head = state.segments[0];
    if (head) {
      setTransform(state.headEl, head.x * cell, head.y * cell);
      state.headEl.style.opacity = opacityText(gain);
      const ex = state.dx > 0 ? cell - state.eyeSize - state.eyePad : state.eyePad;
      const ey = state.dy > 0 ? cell - state.eyeSize - state.eyePad : state.eyePad;
      setTransform(state.eyeEl, ex, ey);
    } else {
      state.headEl.style.opacity = '0';
    }
    for (let i = 0; i < state.bodyEls.length; i++) {
      const el = state.bodyEls[i];
      const seg = state.segments[i + 1];
      if (!seg) {
        el.style.opacity = '0';
        continue;
      }
      const offset = state.bodyOffsets[i];
      setTransform(el, seg.x * cell + offset, seg.y * cell + offset);
      el.style.opacity = opacityText(state.bodyOpacities[i] * gain);
    }
    for (let j = 0; j < state.trailEls.length; j++) {
      const el = state.trailEls[j];
      const seg = state.segments[state.length + j];
      if (!seg) {
        el.style.opacity = '0';
        continue;
      }
      const offset = state.trailOffsets[j];
      setTransform(el, seg.x * cell + offset, seg.y * cell + offset);
      el.style.opacity = opacityText(state.trailOpacities[j] * gain);
    }
  }

  function cancelLoop(state) {
    if (state.rafId !== null) {
      cancelAnimationFrame(state.rafId);
      state.rafId = null;
    }
  }

  function schedule(state) {
    if (state.destroyed || state.paused || state.rafId !== null) return;
    state.rafId = requestAnimationFrame((now) => {
      state.rafId = null;
      tick(state, now);
    });
  }

  function tick(state, now) {
    if (state.destroyed || state.paused) return;
    const hidden = typeof document !== 'undefined' && document.hidden === true;
    if (hidden) {
      /* Nothing moves while the page is hidden; restart the clock cleanly
       * when it comes back so a long background spell is not one big jump. */
      state.lastFrame = null;
      schedule(state);
      return;
    }
    if (state.lastFrame === null) {
      state.lastFrame = now;
      schedule(state);
      return;
    }
    const delta = now - state.lastFrame;
    if (!(delta >= FRAME_MS)) {
      schedule(state);
      return;
    }
    state.lastFrame = now;
    const dt = Math.min(Math.max(delta, 0), MAX_FRAME_DELTA_MS) / 1000;
    state.elapsed += dt;

    if (state.elapsed >= state.nextTurnAt) {
      const clockwise = state.rand() < 0.5;
      const dx = state.dx;
      const dy = state.dy;
      state.dx = clockwise ? -dy : dy;
      state.dy = clockwise ? dx : -dx;
      state.nextTurnAt = state.elapsed + 6 + state.rand() * 4;
    }

    state.acc += dt;
    let steps = 0;
    while (state.acc >= state.stepInterval && steps < MAX_STEPS_PER_FRAME) {
      state.acc -= state.stepInterval;
      advanceHead(state);
      steps++;
    }
    if (steps >= MAX_STEPS_PER_FRAME) state.acc = 0;

    if (state.elapsed - state.lastColorAt >= COLOR_REFRESH_SEC) {
      state.lastColorAt = state.elapsed;
      applyColor(state);
    }
    render(state);
    schedule(state);
  }

  function handleResize(state) {
    if (state.destroyed) return;
    const next = measureViewport(state.root);
    if (next.w === state.viewportW && next.h === state.viewportH) return;
    state.viewportW = next.w;
    state.viewportH = next.h;
    const maxGx = Math.max(0, Math.floor((next.w - state.cell) / state.cell));
    const maxGy = Math.max(0, Math.floor((next.h - state.cell) / state.cell));
    if (maxGx === state.maxGx && maxGy === state.maxGy) return;
    state.maxGx = maxGx;
    state.maxGy = maxGy;
    for (const seg of state.segments) {
      seg.x = clamp(seg.x, 0, maxGx);
      seg.y = clamp(seg.y, 0, maxGy);
    }
    state.gx = clamp(state.gx, 0, maxGx);
    state.gy = clamp(state.gy, 0, maxGy);
    if (state.gx === 0 && state.dx < 0) state.dx = 1;
    else if (state.gx === maxGx && state.dx > 0) state.dx = maxGx === 0 ? 1 : -1;
    if (state.gy === 0 && state.dy < 0) state.dy = 1;
    else if (state.gy === maxGy && state.dy > 0) state.dy = maxGy === 0 ? 1 : -1;
    render(state);
  }

  function handleReducedChange(state, event) {
    if (state.destroyed) return;
    const matches = event && typeof event.matches === 'boolean'
      ? event.matches : !!(state.reduceQuery && state.reduceQuery.matches);
    if (matches === state.reduced) return;
    state.reduced = matches;
    if (matches) {
      cancelLoop(state);
      render(state);
    } else {
      render(state);
      if (!state.paused) {
        state.lastFrame = null;
        schedule(state);
      }
    }
  }

  function removeElement(el) {
    if (!el) return;
    if (typeof el.remove === 'function') el.remove();
    else if (el.parentElement && typeof el.parentElement.removeChild === 'function') {
      el.parentElement.removeChild(el);
    }
  }

  function destroyState(state) {
    if (!state || state.destroyed) return;
    state.destroyed = true;
    state.paused = true;
    cancelLoop(state);
    if (state.onResize && typeof window !== 'undefined'
        && typeof window.removeEventListener === 'function') {
      window.removeEventListener('resize', state.onResize);
    }
    if (state.observer) {
      try { state.observer.disconnect(); } catch (_) { /* already gone */ }
      state.observer = null;
    }
    if (state.reduceQuery && state.onReduce) {
      if (typeof state.reduceQuery.removeEventListener === 'function') {
        state.reduceQuery.removeEventListener('change', state.onReduce);
      } else if (typeof state.reduceQuery.removeListener === 'function') {
        state.reduceQuery.removeListener(state.onReduce);
      }
    }
    removeElement(state.wrap);
    removeElement(state.styleEl);
    if (state.root && state.root.classList) state.root.classList.remove(state.cls);
    if (states.get(state.root) === state) states.delete(state.root);
  }

  function createCell(className, borderPx) {
    const el = document.createElement('div');
    el.className = className;
    el.style.position = 'absolute';
    el.style.left = '0';
    el.style.top = '0';
    el.style.boxSizing = 'border-box';
    el.style.backgroundColor = 'transparent';
    el.style.borderStyle = 'solid';
    el.style.borderWidth = `${borderPx}px`;
    el.style.borderColor = 'currentColor';
    el.style.willChange = 'transform, opacity';
    return el;
  }

  registerWallpaper('oled-snake', {
    options: [
      { key: 'palette', label: 'Palette', type: 'choice', default: 'dragon',
        choices: ['dragon', 'orchid', 'ice', 'ember', 'mono'] },
      { key: 'speed', label: 'Speed', type: 'number', default: 1, min: 0.1, max: 4, step: 0.1 },
      { key: 'length', label: 'Length (cells)', type: 'number', default: 24, min: 6, max: 48, step: 1 },
      { key: 'cell', label: 'Cell size (px)', type: 'number', default: 14, min: 6, max: 28, step: 1 },
      { key: 'intensity', label: 'Intensity', type: 'number', default: 1, min: 0, max: 1, step: 0.05 },
    ],

    apply({ root, options }) {
      if (!root) return;
      const previous = states.get(root);
      if (previous) destroyState(previous);

      const opts = options && typeof options === 'object' ? options : {};
      const paletteKey = Object.prototype.hasOwnProperty.call(PALETTES, opts.palette)
        ? opts.palette : 'dragon';
      const palette = PALETTES[paletteKey];
      const speed = clamp(finiteOr(opts.speed, 1), 0.1, 4);
      const length = Math.round(clamp(finiteOr(opts.length, 24), 6, 48));
      const cell = Math.round(clamp(finiteOr(opts.cell, 14), 6, 28));
      const intensity = clamp(finiteOr(opts.intensity, 1), 0, 1);
      const borderPx = Math.max(1, Math.min(2, Math.round(cell / 16)));

      const suffix = (root.dataset && root.dataset.output) || 'page';
      const cls = `wallpaper-oled-snake-${suffix}`;
      const wrapId = `wallpaper-oled-snake-root-${suffix}`;
      const styleId = `wallpaper-oled-snake-style-${suffix}`;

      let style = document.getElementById(styleId);
      if (!style) {
        style = document.createElement('style');
        style.id = styleId;
        document.head.appendChild(style);
      }
      style.textContent = `
        .${cls} {
          background-image: none !important;
          background-color: transparent !important;
        }
        #${wrapId} {
          position: absolute;
          inset: 0;
          z-index: -1;
          pointer-events: none;
          overflow: hidden;
          background: #000 !important;
        }
        #${wrapId} .snake-cell {
          position: absolute;
          left: 0;
          top: 0;
          box-sizing: border-box;
          background: transparent;
          border: ${borderPx}px solid currentColor;
          will-change: transform, opacity;
        }
        #${wrapId} .snake-head {
          position: absolute;
          left: 0;
          top: 0;
          box-sizing: border-box;
          background: currentColor;
          overflow: hidden;
          will-change: transform, opacity;
        }
        #${wrapId} .snake-eye {
          position: absolute;
          left: 0;
          top: 0;
          background: #000;
          will-change: transform;
        }
      `;
      root.classList.add(cls);

      const wrap = document.createElement('div');
      wrap.id = wrapId;
      wrap.className = 'wallpaper-oled-snake-wrap';
      root.appendChild(wrap);

      const state = {
        root,
        suffix,
        cls,
        styleEl: style,
        wrap,
        palette,
        speed,
        length,
        cell,
        intensity,
        borderPx,
        elapsed: 0,
        acc: 0,
        lastFrame: null,
        lastColorAt: 0,
        rafId: null,
        paused: false,
        destroyed: false,
        reduced: false,
        color: '',
        colorPhase: ((hashString(suffix) % 360) * Math.PI) / 180,
        rand: makeRandom(hashString(suffix) ^ 0x9e3779b9),
        nextTurnAt: 6,
        stepInterval: cell / (BASE_SPEED_PX * speed),
        segments: [],
        bodyEls: [],
        bodyOffsets: [],
        bodyOpacities: [],
        trailEls: [],
        trailOffsets: [],
        trailOpacities: [],
      };
      state.nextTurnAt = 6 + state.rand() * 4;

      const viewport = measureViewport(root);
      state.viewportW = viewport.w;
      state.viewportH = viewport.h;
      state.maxGx = Math.max(0, Math.floor((viewport.w - cell) / cell));
      state.maxGy = Math.max(0, Math.floor((viewport.h - cell) / cell));
      seedSegments(state);

      /* Trail cells first (behind everything), then hollow body rings, then
       * the solid head on top. Sizes are baked once; only transforms/opacity
       * change per tick. */
      for (let j = 0; j < TRAIL_CELLS; j++) {
        const u = TRAIL_CELLS <= 1 ? 0 : j / (TRAIL_CELLS - 1);
        const size = Math.max(2, Math.round(cell * (0.50 - 0.18 * u)));
        const el = createCell('snake-cell snake-trail', borderPx);
        el.style.width = `${size}px`;
        el.style.height = `${size}px`;
        el.style.zIndex = '0';
        state.trailEls.push(el);
        state.trailOffsets.push(Math.round((cell - size) / 2));
        state.trailOpacities.push(0.18 - 0.14 * u);
        wrap.appendChild(el);
      }
      const bodyCount = length - 1;
      for (let i = 0; i < bodyCount; i++) {
        const t = bodyCount <= 1 ? 0 : i / (bodyCount - 1);
        const size = Math.max(3, Math.round(cell * (0.90 - 0.35 * t)));
        const el = createCell('snake-cell', borderPx);
        el.style.width = `${size}px`;
        el.style.height = `${size}px`;
        el.style.zIndex = '1';
        state.bodyEls.push(el);
        state.bodyOffsets.push(Math.round((cell - size) / 2));
        state.bodyOpacities.push(0.95 - 0.70 * t);
        wrap.appendChild(el);
      }

      const eyeSize = Math.max(2, Math.min(3, Math.round(cell * 0.18)));
      const headEl = document.createElement('div');
      headEl.className = 'snake-head';
      headEl.style.position = 'absolute';
      headEl.style.left = '0';
      headEl.style.top = '0';
      headEl.style.boxSizing = 'border-box';
      headEl.style.backgroundColor = 'currentColor';
      headEl.style.width = `${cell}px`;
      headEl.style.height = `${cell}px`;
      headEl.style.overflow = 'hidden';
      headEl.style.willChange = 'transform, opacity';
      headEl.style.zIndex = '2';
      const eyeEl = document.createElement('div');
      eyeEl.className = 'snake-eye';
      eyeEl.style.position = 'absolute';
      eyeEl.style.left = '0';
      eyeEl.style.top = '0';
      eyeEl.style.width = `${eyeSize}px`;
      eyeEl.style.height = `${eyeSize}px`;
      eyeEl.style.backgroundColor = '#000';
      eyeEl.style.willChange = 'transform';
      headEl.appendChild(eyeEl);
      wrap.appendChild(headEl);

      state.headEl = headEl;
      state.eyeEl = eyeEl;
      state.eyeSize = eyeSize;
      state.eyePad = Math.max(2, Math.round(cell * 0.14));

      state.reduceQuery = typeof window !== 'undefined' && typeof window.matchMedia === 'function'
        ? window.matchMedia('(prefers-reduced-motion: reduce)') : null;
      state.reduced = !!(state.reduceQuery && state.reduceQuery.matches);

      applyColor(state);
      render(state);

      state.onResize = () => handleResize(state);
      if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
        window.addEventListener('resize', state.onResize);
      }
      const Observer = typeof window !== 'undefined' && window.ResizeObserver
        ? window.ResizeObserver
        : (typeof ResizeObserver !== 'undefined' ? ResizeObserver : null);
      if (typeof Observer === 'function') {
        try {
          state.observer = new Observer(() => handleResize(state));
          state.observer.observe(root);
        } catch (_) {
          state.observer = null;
        }
      }
      if (state.reduceQuery) {
        state.onReduce = (event) => handleReducedChange(state, event);
        if (typeof state.reduceQuery.addEventListener === 'function') {
          state.reduceQuery.addEventListener('change', state.onReduce);
        } else if (typeof state.reduceQuery.addListener === 'function') {
          state.reduceQuery.addListener(state.onReduce);
        }
      }

      states.set(root, state);
      if (!state.reduced) schedule(state);
    },

    clear({ root }) {
      if (!root) return;
      const state = states.get(root);
      if (state) {
        destroyState(state);
        return;
      }
      const suffix = (root.dataset && root.dataset.output) || 'page';
      if (root.classList) root.classList.remove(`wallpaper-oled-snake-${suffix}`);
      const wrapId = `wallpaper-oled-snake-root-${suffix}`;
      const styleId = `wallpaper-oled-snake-style-${suffix}`;
      if (typeof document !== 'undefined' && typeof document.getElementById === 'function') {
        removeElement(document.getElementById(wrapId));
        removeElement(document.getElementById(styleId));
      }
    },

    pause({ root }) {
      if (!root) return;
      const state = states.get(root);
      if (!state || state.destroyed) return;
      state.paused = true;
      cancelLoop(state);
    },

    resume({ root }) {
      if (!root) return;
      const state = states.get(root);
      if (!state || state.destroyed || !state.paused) return;
      state.paused = false;
      state.lastFrame = null;
      if (!state.reduced) schedule(state);
    },
  });
})();
