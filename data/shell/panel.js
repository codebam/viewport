/* OLED panel-drive measurement: the numbers the wallpapers/oled/ art is built
 * to, made available to the shell so a wallpaper extension can be checked
 * against them and a widget can show what the desk is costing the panel.
 *
 * Burn-in is exposure — light × time in one place — and the unit that ages a
 * subpixel is emitted light, which is LINEAR. Pixel values are sRGB, which is
 * not: sRGB 0.5 is linear 0.214. So every frame is measured in linear drive:
 *
 *   apl      mean linear drive over the frame — the light emitted
 *   drive50  fraction of pixels over half drive — a pixel running hard
 *   max      brightest pixel in sRGB — whether the frame reads at all
 *   over25   fraction over 25% grey — a wash lights the whole panel
 *
 * The budgets are the ones the baked pool keeps (see wallpapers/oled/README in
 * the nixos config): apl < 8%, drive50 < 0.8%, peak 0.40..0.95, over25 < 62%.
 *
 * Sampling rasterises the live DOM through an SVG foreignObject — the only way
 * to read back what CSS actually painted — with the computed styles inlined
 * property by property. (getComputedStyle().cssText is empty in some engines,
 * CEF among them, so it cannot be used.) The result is a still of the current
 * frame; an animated wallpaper is sampled again to see another moment.
 */

/* The drive budgets a wallpaper should keep. `max` is a ceiling here; the
 * "reads at all" floor is reported separately, not treated as a violation. */
const OLED_BUDGETS = { apl: 0.08, drive50: 0.008, max: 0.95, over25: 0.62 };

/* Sampling is a one-off read, but a 4K panel is a lot of pixels to walk; cap
 * the longest side so the cost stays bounded. The metrics are fractions, so a
 * smaller sample is representative. */
const OLED_SAMPLE_MAX = 1024;

function srgbToLinear(c) {
  c /= 255;
  return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
}

/* The four metrics from raw RGBA bytes. */
function measureImageData(data, width, height) {
  let sum = 0, over50 = 0, over25 = 0, max = 0;
  const n = width * height;
  for (let i = 0; i < data.length; i += 4) {
    const r = data[i], g = data[i + 1], b = data[i + 2];
    const l = 0.2126 * srgbToLinear(r) + 0.7152 * srgbToLinear(g)
      + 0.0722 * srgbToLinear(b);
    sum += l;
    if (l > 0.5) over50++;
    if ((r + g + b) / 3 / 255 > 0.25) over25++;
    const mx = Math.max(r, g, b) / 255;
    if (mx > max) max = mx;
  }
  return { apl: sum / n, drive50: over50 / n, over25: over25 / n, max };
}

/* Which budget lines a measurement crosses, as human-readable reasons. Empty
 * means the frame is within budget. */
function oledBudgetViolations(m) {
  const v = [];
  if (m.apl >= OLED_BUDGETS.apl) {
    v.push(`mean drive ${(m.apl * 100).toFixed(1)}% >= 8%`);
  }
  if (m.drive50 >= OLED_BUDGETS.drive50) {
    v.push(`pixels over half drive ${(m.drive50 * 100).toFixed(2)}% >= 0.8%`);
  }
  if (m.max > OLED_BUDGETS.max) {
    v.push(`peak ${m.max.toFixed(2)} > 0.95`);
  }
  if (m.over25 >= OLED_BUDGETS.over25) {
    v.push(`wash ${(m.over25 * 100).toFixed(0)}% >= 62%`);
  }
  return v;
}

/* Copy the live computed styles onto a clone, property by property. The clone
 * is detached, so its own computed style is empty — the styles have to come
 * from the live element, matched by document order (cloneNode preserves it). */
function inlineComputedStyles(liveEl, clone) {
  const src = [liveEl, ...liveEl.querySelectorAll('*')];
  const dst = [clone, ...clone.querySelectorAll('*')];
  for (let i = 0; i < src.length; i++) {
    const cs = getComputedStyle(src[i]);
    for (const prop of cs) dst[i].style.setProperty(prop, cs.getPropertyValue(prop));
  }
}

/* Rasterise a styled clone through a foreignObject and measure it. */
function rasterizeClone(clone, width, height) {
  return new Promise((resolve, reject) => {
    clone.style.position = 'relative';
    clone.style.left = '0';
    clone.style.top = '0';
    clone.style.width = width + 'px';
    clone.style.height = height + 'px';
    clone.style.margin = '0';
    clone.setAttribute('xmlns', 'http://www.w3.org/1999/xhtml');
    const xml = new XMLSerializer().serializeToString(clone);
    const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}">`
      + `<foreignObject width="100%" height="100%">${xml}</foreignObject></svg>`;
    const img = new Image();
    img.onload = () => {
      try {
        const cv = document.createElement('canvas');
        cv.width = width;
        cv.height = height;
        const ctx = cv.getContext('2d');
        ctx.drawImage(img, 0, 0, width, height);
        const data = ctx.getImageData(0, 0, width, height).data;
        resolve(measureImageData(data, width, height));
      } catch (error) {
        reject(error);
      }
    };
    img.onerror = () => reject(new Error('could not rasterise the wallpaper'));
    img.src = 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(svg);
  });
}

/* Measure one element as it currently renders. */
function sampleElement(el, width, height) {
  const clone = el.cloneNode(true);
  inlineComputedStyles(el, clone);
  return rasterizeClone(clone, width, height);
}

/* The shell's own children that are not wallpaper: windows, the bar and the
 * rest of the furniture. Stripped from the sample so the measurement is the
 * background alone, not the windows drawn over it. The film element goes too —
 * a video frame cannot be read back through a foreignObject. */
const WALLPAPER_SAMPLE_STRIP = [
  '.windows', '.bar', '.notifications', '.empty', '.workspaces',
  '.taskbar', '.mode', '.status-osd', '.wallpaper-media',
];

/* Measure an output's wallpaper: its desktop element with the shell furniture
 * removed, at a bounded sample size. */
function sampleWallpaper(rootEl) {
  const cw = rootEl.clientWidth || rootEl.offsetWidth || 1;
  const ch = rootEl.clientHeight || rootEl.offsetHeight || 1;
  const scale = Math.min(1, OLED_SAMPLE_MAX / Math.max(cw, ch));
  const width = Math.max(1, Math.round(cw * scale));
  const height = Math.max(1, Math.round(ch * scale));
  const clone = rootEl.cloneNode(true);
  inlineComputedStyles(rootEl, clone);
  for (const sel of WALLPAPER_SAMPLE_STRIP) {
    for (const node of clone.querySelectorAll(sel)) node.remove();
  }
  return rasterizeClone(clone, width, height);
}

/* The panel-drive bar widget: a live reading of what the wallpaper is costing
 * the panel, opt-in by naming "panel" in `bar_items`. Unlike the cpu/memory
 * modules, which the compositor feeds, this one feeds itself — it samples each
 * output's wallpaper on a slow interval and draws the mean drive. The wallpaper
 * drifts on periods of tens of seconds, so a few seconds between samples is
 * live enough; the timer only runs while a bar actually carries the module, so
 * a desk that never asks for it pays nothing.
 *
 * Beside the percentage it draws a sparkline: the last PANEL_SPARKLINE_MAX mean
 * drives as one small line, so a wallpaper that is creeping up reads as a
 * slope rather than as a number that has to be remembered. The ring is per
 * output — each bar shows its own wallpaper's cost — and bounded: the samples
 * are taken every few seconds for as long as the session runs, so an
 * unbounded history would grow without limit to draw a line 32px wide. */
const PANEL_WIDGET_INTERVAL = 5000;
const PANEL_SPARKLINE_MAX = 26;
let panelWidgetTimer = null;

/* The mean-drive history per output name, newest last. A Map keyed by name
 * rather than hung off the output object, which the shell replaces wholesale
 * on every output.layout — history hung on it would be dropped by a monitor
 * reconnect, and left behind by one that went away. */
const panelSparklineByOutput = new Map();

/* The samples kept for an output, oldest first. Empty for an output with no
 * ring — never mounted, or unmounted and forgotten. Read as a copy by the
 * caller that only looks; the drawing below slices rather than handing the
 * ring itself out. */
function panelSparklineSamples(output) {
  if (!output || typeof output.name !== 'string') return [];
  const ring = panelSparklineByOutput.get(output.name);
  return ring ? ring.slice() : [];
}

/* Forget an output's history, or every output's. The ring is sampled only
 * while a bar carries the module, so it is dropped when the last bar stops
 * carrying it: a remount starts a fresh line rather than resuming one from
 * before the module went away, and a history nobody can see costs nothing to
 * keep but memory. */
function resetPanelSparkline(output) {
  if (output === undefined) panelSparklineByOutput.clear();
  else if (output && typeof output.name === 'string') {
    panelSparklineByOutput.delete(output.name);
  }
}

/* One sample into an output's ring, which stays the newest
 * PANEL_SPARKLINE_MAX of them. */
function panelSparklinePush(output, apl) {
  if (!output || typeof output.name !== 'string') return;
  let ring = panelSparklineByOutput.get(output.name);
  if (!ring) {
    ring = [];
    panelSparklineByOutput.set(output.name, ring);
  }
  ring.push(apl);
  if (ring.length > PANEL_SPARKLINE_MAX) {
    ring.splice(0, ring.length - PANEL_SPARKLINE_MAX);
  }
}

/* The polyline points for a ring in a 32x10 frame: one point per sample,
 * oldest at the left, mean drive 0 at the bottom and full drive at the top.
 * The drive budget is 8%, so a line scaled to full drive would hug the
 * bottom of its frame for every wallpaper within budget — the slope is the
 * signal, so the 0..16% band is stretched over the frame instead, with
 * anything past it clamped to the top edge. Fewer than two finite samples
 * is not a line, so it draws nothing rather than a dot that reads as data. */
const PANEL_SPARKLINE_WIDTH = 32;
const PANEL_SPARKLINE_HEIGHT = 10;
const PANEL_SPARKLINE_FULL = 0.16;

function panelSparklinePoints(samples) {
  const kept = (Array.isArray(samples) ? samples : [])
    .filter((v) => Number.isFinite(v));
  if (kept.length < 2) return '';
  const step = (PANEL_SPARKLINE_WIDTH - 2) / (kept.length - 1);
  const fmt = (n) => {
    const s = n.toFixed(1);
    return s.endsWith('.0') ? s.slice(0, -2) : s;
  };
  return kept.map((v, i) => {
    const x = 1 + i * step;
    const y = 9 - Math.min(1, Math.max(0, v / PANEL_SPARKLINE_FULL)) * 8;
    return `${fmt(x)},${fmt(y)}`;
  }).join(' ');
}

/* The sparkline element standing in a panel module, built once and kept like
 * the mpris widget's parts: the module is redrawn on each sample, and
 * replacing the SVG every time would be an element and a repaint of the bar
 * to move one polyline. `hidden` until there is a line to draw, so the
 * module with one sample is the percentage alone, as it was before. */
function panelSparklineEl(moduleEl) {
  let svg = moduleEl._panelSparkline;
  if (!svg) {
    svg = document.createElement('svg');
    svg.className = 'panel-sparkline';
    svg.setAttribute('viewBox', `0 0 ${PANEL_SPARKLINE_WIDTH} ${PANEL_SPARKLINE_HEIGHT}`);
    svg.setAttribute('aria-hidden', 'true');
    const line = document.createElement('polyline');
    line.setAttribute('fill', 'none');
    line.setAttribute('points', '');
    svg.append(line);
    moduleEl._panelSparkline = svg;
    moduleEl.append(svg);
  } else if (svg.parentNode !== moduleEl) {
    /* Anything that cleared the module out from under the cache detaches
       the SVG, as with the mpris widget's parts: a line drawn into a
       detached element is a change nobody sees. */
    moduleEl.append(svg);
  }
  return svg;
}

/* The outputs whose bar carries a panel module right now. */
function panelWidgetOutputs() {
  const list = [];
  for (const output of outputs.values()) {
    if (output.modules && output.modules.panel) list.push(output);
  }
  return list;
}

/* Draw one measurement onto an output's panel module. Split from the sampling
 * so it can be checked on its own. The module may have gone away while the
 * sample was in flight, so it is read back fresh. */
function drawPanelReading(output, m) {
  const el = output.modules && output.modules.panel;
  if (!el) return;
  const apl = (m.apl * 100).toFixed(1);
  setModule(el, ` 󰍹 ${apl}%`);
  setModuleTitle(el,
    `panel drive — mean ${apl}%, peak ${(m.max * 100).toFixed(0)}%, `
    + `over half drive ${(m.drive50 * 100).toFixed(2)}%, `
    + `wash ${(m.over25 * 100).toFixed(0)}%`);
  /* The sparkline is the history the percentage has no room for: keep the
     sample, then move only the polyline. The percentage above is text, so
     setModule replaced the module's children and the SVG is rebuilt into
     the same module element — which is why this runs after it. */
  panelSparklinePush(output, m.apl);
  const svg = panelSparklineEl(el);
  const points = panelSparklinePoints(panelSparklineSamples(output));
  const line = svg.children[0];
  if (line.getAttribute('points') !== points) line.setAttribute('points', points);
  const hidden = points === '';
  if (svg.hidden !== hidden) svg.hidden = hidden;
}

function renderPanelWidget() {
  for (const output of panelWidgetOutputs()) {
    sampleWallpaper(output.el)
      .then((m) => drawPanelReading(output, m))
      .catch(() => { /* a sample that cannot rasterise leaves the last reading */ });
  }
}

/* Start the sampling timer when a bar asks for the widget, stop it when none
 * does. Called after every bar rebuild. */
function syncPanelWidget() {
  /* A removed output or one whose bar no longer carries the module has no
     ring to keep: prune it here so a removed monitor cannot leave a history
     behind for the life of the session. */
  for (const name of [...panelSparklineByOutput.keys()]) {
    const output = outputs.get(name);
    if (!output || !output.modules || !output.modules.panel) {
      panelSparklineByOutput.delete(name);
    }
  }
  const wanted = panelWidgetOutputs().length > 0;
  if (wanted && panelWidgetTimer === null) {
    renderPanelWidget();
    panelWidgetTimer = setInterval(renderPanelWidget, PANEL_WIDGET_INTERVAL);
  } else if (!wanted && panelWidgetTimer !== null) {
    clearInterval(panelWidgetTimer);
    panelWidgetTimer = null;
    /* Nobody is sampling any more: the rings go with the timer, so a bar
       that asks for the module again starts its line from the first sample
       rather than from wherever it stopped. */
    resetPanelSparkline();
  }
}
