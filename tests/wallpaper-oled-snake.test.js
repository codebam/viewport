/* SPDX-License-Identifier: MIT
 *
 * The OLED snake wallpaper extension, without a browser.
 *
 * Loads examples/wallpapers/oled-snake.js against a minimal DOM stub that
 * captures registerWallpaper(), then drives the real descriptor: registration,
 * options defaults/clamps, per-output DOM/styles, the hollow body rings and
 * solid head, stepping + edge reflections, 90-degree turns, pause/resume,
 * hidden-page skipping, reduced motion, and complete teardown. There is no
 * rendering engine here; style assertions read the inline styles and the
 * injected stylesheet text, not pixels.
 *
 *   node tests/wallpaper-oled-snake.test.js
 */
const fs = require('fs');
const path = require('path');
const vm = require('vm');
const { execFileSync } = require('child_process');

let failures = 0;

function check(what, ok) {
  console.log(`${ok ? 'ok   ' : 'not ok'} ${what}`);
  if (!ok) failures++;
}

/* ------------------------------------------------------------------------ *
 * Minimal DOM stub
 * ------------------------------------------------------------------------ */

function makeStyle() {
  const style = {};
  Object.defineProperty(style, 'setProperty', {
    enumerable: false,
    value: (name, value) => { style[name] = String(value); },
  });
  Object.defineProperty(style, 'getPropertyValue', {
    enumerable: false,
    value: (name) => (style[name] === undefined ? '' : String(style[name])),
  });
  Object.defineProperty(style, 'removeProperty', {
    enumerable: false,
    value: (name) => { delete style[name]; },
  });
  return style;
}

class El {
  constructor(tag) {
    this.tagName = tag;
    this.children = [];
    this.parentElement = null;
    this.dataset = {};
    this._classes = new Set();
    this.style = makeStyle();
    this.id = '';
    this.textContent = '';
    this.clientWidth = 0;
    this.clientHeight = 0;
    this.listeners = {};
  }
  get className() { return [...this._classes].join(' '); }
  set className(value) {
    this._classes = new Set(String(value).split(/\s+/).filter(Boolean));
  }
  get classList() {
    const self = this;
    return {
      add: (...names) => names.forEach((name) => self._classes.add(name)),
      remove: (...names) => names.forEach((name) => self._classes.delete(name)),
      toggle: (name, on) => {
        const want = on === undefined ? !self._classes.has(name) : !!on;
        if (want) self._classes.add(name);
        else self._classes.delete(name);
      },
      contains: (name) => self._classes.has(name),
    };
  }
  appendChild(node) { this.append(node); return node; }
  append(...nodes) {
    for (const node of nodes) {
      if (!node) continue;
      if (node.parentElement) node.parentElement.removeChild(node);
      node.parentElement = this;
      this.children.push(node);
    }
  }
  removeChild(node) {
    this.children = this.children.filter((child) => child !== node);
    if (node.parentElement === this) node.parentElement = null;
  }
  remove() {
    if (this.parentElement) this.parentElement.removeChild(this);
  }
  addEventListener(type, fn) {
    (this.listeners[type] ??= []).push(fn);
  }
  removeEventListener(type, fn) {
    this.listeners[type] = (this.listeners[type] ?? []).filter((f) => f !== fn);
  }
  getBoundingClientRect() {
    return {
      left: 0, top: 0,
      width: this.clientWidth, height: this.clientHeight,
    };
  }
}

function findById(el, id) {
  if (!el) return null;
  if (el.id === id) return el;
  for (const child of el.children) {
    const hit = findById(child, id);
    if (hit) return hit;
  }
  return null;
}

function allByClass(el, name, out = []) {
  if (!el) return out;
  for (const child of el.children) {
    if (child.classList && child.classList.contains(name)) out.push(child);
    allByClass(child, name, out);
  }
  return out;
}

const repoRoot = path.join(__dirname, '..');
const wallpaperDir = path.join(repoRoot, 'examples', 'wallpapers');
const extensionRel = path.join('examples', 'wallpapers', 'oled-snake.js');
const testRel = path.join('tests', 'wallpaper-oled-snake.test.js');
const wallpaperFiles = fs.readdirSync(wallpaperDir)
  .filter((name) => name.endsWith('.js')).sort();
const snakeEntry = wallpaperFiles.find((name) =>
  /registerWallpaper\(\s*['"]oled-snake['"]/.test(
    fs.readFileSync(path.join(wallpaperDir, name), 'utf8')));
const source = fs.readFileSync(
  path.join(wallpaperDir, 'oled-snake.js'),
  'utf8',
);

function createEnvironment({ reducedMotion = false } = {}) {
  const head = new El('head');
  const registered = [];
  const rafQueue = new Map();
  const cancelled = [];
  let rafSeq = 0;
  const docListeners = {};
  const windowListeners = {};
  const mediaListeners = new Set();
  let mediaMatches = reducedMotion;

  const document = {
    head,
    hidden: false,
    createElement: (tag) => new El(tag),
    getElementById(id) {
      return findById(head, id);
    },
    addEventListener(type, fn) {
      (docListeners[type] ??= new Set()).add(fn);
    },
    removeEventListener(type, fn) {
      docListeners[type]?.delete(fn);
    },
  };

  const window = {
    innerWidth: 1920,
    innerHeight: 1080,
    addEventListener(type, fn) {
      (windowListeners[type] ??= new Set()).add(fn);
    },
    removeEventListener(type, fn) {
      windowListeners[type]?.delete(fn);
    },
    matchMedia() {
      return {
        get matches() { return mediaMatches; },
        addEventListener(type, fn) {
          if (type === 'change') mediaListeners.add(fn);
        },
        removeEventListener(type, fn) {
          if (type === 'change') mediaListeners.delete(fn);
        },
        addListener(fn) { mediaListeners.add(fn); },
        removeListener(fn) { mediaListeners.delete(fn); },
      };
    },
  };

  function requestAnimationFrame(callback) {
    const id = ++rafSeq;
    rafQueue.set(id, callback);
    return id;
  }
  function cancelAnimationFrame(id) {
    if (rafQueue.delete(id)) cancelled.push(id);
  }

  const sandbox = {
    registerWallpaper(name, descriptor) {
      registered.push({ name, descriptor });
    },
    document,
    window,
    requestAnimationFrame,
    cancelAnimationFrame,
    console,
  };
  const baseGlobals = Object.keys(sandbox);
  vm.createContext(sandbox);
  vm.runInContext(source, sandbox, { filename: 'oled-snake.js' });
  const leakedGlobals = Object.keys(sandbox).filter((key) => !baseGlobals.includes(key));

  function runFrame(timestamp) {
    const entries = [...rafQueue.entries()];
    rafQueue.clear();
    for (const [, callback] of entries) callback(timestamp);
    return entries.length;
  }

  function makeRoot(output, width, height) {
    const root = new El('div');
    root.dataset.output = output;
    root.clientWidth = width;
    root.clientHeight = height;
    return root;
  }

  return {
    descriptor: registered[0]?.descriptor,
    registered,
    leakedGlobals,
    document,
    window,
    head,
    runFrame,
    makeRoot,
    rafQueue,
    cancelled,
    windowListeners,
    mediaListeners,
    setMediaMatches(value) { mediaMatches = value; },
  };
}

function posOf(el) {
  const match = /^translate3d\((-?[\d.]+)px,\s*(-?[\d.]+)px,\s*0\)$/
    .exec(el.style.transform || '');
  return match ? { x: Number(match[1]), y: Number(match[2]) } : null;
}

function rgbOf(css) {
  const match = /^rgb\((\d+),\s*(\d+),\s*(\d+)\)$/.exec(css || '');
  return match ? [Number(match[1]), Number(match[2]), Number(match[3])] : null;
}

function tree(root) {
  const wrap = [...root.children].find((child) =>
    /^wallpaper-oled-snake-root-/.test(child.id) && child.id === 'wallpaper-oled-snake-root-'
      + root.dataset.output);
  const cells = allByClass(wrap, 'snake-cell');
  return {
    wrap,
    head: allByClass(wrap, 'snake-head')[0],
    eye: allByClass(wrap, 'snake-eye')[0],
    body: cells.filter((el) => !el.classList.contains('snake-trail')),
    trail: cells.filter((el) => el.classList.contains('snake-trail')),
  };
}

/* ------------------------------------------------------------------------ *
 * Registration + options schema
 * ------------------------------------------------------------------------ */

const env = createEnvironment();
check('oled-snake is discovered as an example wallpaper script',
  wallpaperFiles.includes('oled-snake.js') && snakeEntry === 'oled-snake.js');
check('loading the file registers oled-snake exactly once',
  env.registered.length === 1 && env.registered[0].name === 'oled-snake');
check('loading the file is additive: no globals leak beyond registerWallpaper',
  env.leakedGlobals.length === 0);

/* The change that introduced the extension must itself be additive: only new
 * files added, no unrelated tracked file modified or deleted. Opt-in via
 * OLED_SNAKE_CHECK_DIFF=1 because CI checks out with fetch-depth: 1, where
 * git log --diff-filter=A resolves to HEAD (a merge/later commit) rather than
 * the introducing commit. */
if (process.env.OLED_SNAKE_CHECK_DIFF === '1') {
  function gitOut(args) {
    try {
      return execFileSync('git', args, {
        cwd: repoRoot,
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore'],
      }).trim();
    } catch (_) {
      return null;
    }
  }
  const introCommit = (gitOut(['log', '--diff-filter=A', '--format=%H', '--', extensionRel]) || '')
    .split('\n')[0];
  let introEntries = null;
  if (introCommit) {
    const status = gitOut(['diff-tree', '--no-commit-id', '--name-status', '-r', introCommit]);
    if (status !== null) {
      introEntries = status.split('\n').filter(Boolean).map((line) => {
        const [code, ...rest] = line.split('\t');
        return { code, file: rest.join('\t') };
      });
    }
  }
  const introFiles = (introEntries ?? []).map((entry) => entry.file);
  const isShallow = gitOut(['rev-parse', '--is-shallow-repository']) === 'true';
  check('the introducing change is additive-only: no unrelated tracked file modified',
    !!introCommit && !!introEntries
      && introEntries.every((entry) => entry.code === 'A')
      && introFiles.includes(extensionRel) && introFiles.includes(testRel)
      && (isShallow || introEntries.length === 2));
}

const header = source.slice(0, source.indexOf('*/') + 2);
const panelSource = fs.readFileSync(path.join(repoRoot, 'data', 'shell', 'panel.js'), 'utf8');
check('header records the panel.js OLED budgets, linear drive and 1024 sample cap',
  /apl/.test(header) && /drive50/.test(header) && /over25/.test(header)
    && /linear/i.test(header) && /1024/.test(header)
    && /8%/.test(header) && /0\.8%/.test(header) && /0\.95/.test(header) && /62%/.test(header)
    && /OLED_BUDGETS = \{ apl: 0\.08, drive50: 0\.008, max: 0\.95, over25: 0\.62 \}/.test(panelSource)
    && /OLED_SAMPLE_MAX = 1024/.test(panelSource));
const desc = env.descriptor;
check('the descriptor exposes apply, clear, pause and resume',
  !!desc && ['apply', 'clear', 'pause', 'resume']
    .every((key) => typeof desc[key] === 'function'));

const options = new Map((desc?.options ?? []).map((entry) => [entry.key, entry]));
check('options declare palette, speed, length, cell and intensity',
  ['palette', 'speed', 'length', 'cell', 'intensity']
    .every((key) => options.has(key)) && options.size === 5);
check('palette is a choice defaulting to dragon with five palettes',
  options.get('palette')?.type === 'choice'
    && options.get('palette')?.default === 'dragon'
    && JSON.stringify(options.get('palette')?.choices)
      === JSON.stringify(['dragon', 'orchid', 'ice', 'ember', 'mono']));
check('number options carry the documented types, bounds and defaults',
  ['speed', 'length', 'cell', 'intensity'].every((key) => options.get(key)?.type === 'number')
    && options.get('speed')?.default === 1 && options.get('speed')?.min === 0.1
    && options.get('speed')?.max === 4
    && options.get('length')?.default === 24 && options.get('length')?.min === 6
    && options.get('length')?.max === 48
    && options.get('cell')?.default === 14 && options.get('cell')?.min === 6
    && options.get('cell')?.max === 28
    && options.get('intensity')?.default === 1 && options.get('intensity')?.min === 0
    && options.get('intensity')?.max === 1);

/* ------------------------------------------------------------------------ *
 * Two outputs: per-output namespaces, styles, hollow body + solid head
 * ------------------------------------------------------------------------ */

const CELL = 14;
const rootA = env.makeRoot('DP-1', 280, 210); // 20 x 15 cells: max (19, 14)
const rootB = env.makeRoot('DP-3', 210, 140); // 15 x 10 cells with cell 10
desc.apply({ root: rootA, options: {} });
desc.apply({
  root: rootB,
  options: { palette: 'ice', speed: 2, length: 8, cell: 10, intensity: 0.5 },
});

const a = tree(rootA);
const b = tree(rootB);
const styleA = findById(env.head, 'wallpaper-oled-snake-style-DP-1');
const styleB = findById(env.head, 'wallpaper-oled-snake-style-DP-3');
check('two outputs get distinct classes, wraps and stylesheets',
  rootA.classList.contains('wallpaper-oled-snake-DP-1')
    && !rootA.classList.contains('wallpaper-oled-snake-DP-3')
    && rootB.classList.contains('wallpaper-oled-snake-DP-3')
    && a.wrap?.id === 'wallpaper-oled-snake-root-DP-1'
    && b.wrap?.id === 'wallpaper-oled-snake-root-DP-3'
    && a.wrap !== b.wrap && styleA && styleB && styleA !== styleB);
check('each stylesheet is namespaced to its output and has a true black ground',
  styleA.textContent.includes('.wallpaper-oled-snake-DP-1')
    && styleA.textContent.includes('#wallpaper-oled-snake-root-DP-1')
    && styleA.textContent.includes('background: #000')
    && styleA.textContent.includes('background-image: none')
    && styleB.textContent.includes('#wallpaper-oled-snake-root-DP-3')
    && !styleB.textContent.includes('wallpaper-oled-snake-root-DP-1'));
check('stylesheet gives body rings transparent interior + solid border, head solid',
  styleA.textContent.includes('background: transparent')
    && styleA.textContent.includes('solid currentColor')
    && /\.snake-head\s*\{[^}]*background:\s*currentColor/.test(styleA.textContent)
    && !/\.snake-head\s*\{[^}]*\bborder\s*:/.test(styleA.textContent));

check('default output draws one head, length-1 body cells and five trail cells',
  a.head && a.body.length === 23 && a.trail.length === 5);
check('body cells are hollow bordered squares',
  a.body.every((el) =>
    el.style.boxSizing === 'border-box'
    && el.style.backgroundColor === 'transparent'
    && el.style.borderStyle === 'solid'
    && el.style.borderWidth === '1px'
    && el.style.borderColor === 'currentColor'));
check('body tapers from tail to neck and outlines fade neck to tail',
  parseFloat(a.body[0].style.width) > parseFloat(a.body[a.body.length - 1].style.width)
    && parseFloat(a.body[0].style.width) <= Math.round(CELL * 0.9)
    && parseFloat(a.body[a.body.length - 1].style.width) >= Math.round(CELL * 0.55) - 1
    && parseFloat(a.body[0].style.opacity) <= 0.95
    && parseFloat(a.body[0].style.opacity) > parseFloat(a.body[a.body.length - 1].style.opacity)
    && parseFloat(a.body[a.body.length - 1].style.opacity) >= 0.25);
check('head is a solid 1-cell square with the brightest opacity',
  a.head.style.width === '14px' && a.head.style.height === '14px'
    && a.head.style.backgroundColor === 'currentColor'
    && a.head.style.borderStyle !== 'solid'
    && parseFloat(a.head.style.opacity) === 1);
check('head carries a 2-3px dark eye notch',
  a.eye && a.eye.style.backgroundColor === '#000'
    && parseFloat(a.eye.style.width) >= 2 && parseFloat(a.eye.style.width) <= 3
    && parseFloat(a.eye.style.height) >= 2 && parseFloat(a.eye.style.height) <= 3);
check('second output keeps its own options and element pool',
  b.head.style.width === '10px' && b.body.length === 7 && b.trail.length === 5
    && Math.abs(parseFloat(b.head.style.opacity) - 0.5) < 0.001
    && a.wrap.style.color !== b.wrap.style.color);

const rgbA0 = rgbOf(a.wrap.style.color);
const rgbB0 = rgbOf(b.wrap.style.color);
check('palette colours parse and never exceed 0.85 sRGB',
  rgbA0 && rgbB0 && Math.max(...rgbA0) <= 216 && Math.max(...rgbB0) <= 216);

/* ------------------------------------------------------------------------ *
 * Stepping, edge bounces (first 4s, before the first 6-10s turn)
 * ------------------------------------------------------------------------ */

const maxXA = 19 * CELL;
const maxYA = 14 * CELL;
env.runFrame(0);
const points = [posOf(a.head)];
const colors = new Set([a.wrap.style.color]);
check('head has an initial grid transform', !!points[0]);
for (let i = 1; i <= 40; i++) {
  env.runFrame(i * 100);
  points.push(posOf(a.head));
  colors.add(a.wrap.style.color);
}
const inBounds = points.every((p) =>
  p && p.x >= 0 && p.x <= maxXA && p.y >= 0 && p.y <= maxYA
  && p.x % CELL === 0 && p.y % CELL === 0);
check('head stays on the grid inside the viewport', inBounds);
const oneStepPerFrame = [];
for (let i = 1; i < points.length; i++) {
  oneStepPerFrame.push(
    Math.abs(points[i].x - points[i - 1].x) === CELL
    && Math.abs(points[i].y - points[i - 1].y) === CELL,
  );
}
check('head advances one grid cell per step on both axes',
  oneStepPerFrame.every(Boolean));

const xs = new Set(points.map((p) => p.x));
const ys = new Set(points.map((p) => p.y));
check('head reaches all four screen edges',
  xs.has(0) && xs.has(maxXA) && ys.has(0) && ys.has(maxYA));

const bounce = {
  left: { hits: 0, reflected: 0 },
  right: { hits: 0, reflected: 0 },
  top: { hits: 0, reflected: 0 },
  bottom: { hits: 0, reflected: 0 },
};
for (let i = 1; i < points.length - 1; i++) {
  const prev = points[i - 1];
  const cur = points[i];
  const next = points[i + 1];
  if (cur.x === 0 && prev.x > 0) {
    bounce.left.hits++;
    if (next.x > 0) bounce.left.reflected++;
  }
  if (cur.x === maxXA && prev.x < maxXA) {
    bounce.right.hits++;
    if (next.x < maxXA) bounce.right.reflected++;
  }
  if (cur.y === 0 && prev.y > 0) {
    bounce.top.hits++;
    if (next.y > 0) bounce.top.reflected++;
  }
  if (cur.y === maxYA && prev.y < maxYA) {
    bounce.bottom.hits++;
    if (next.y < maxYA) bounce.bottom.reflected++;
  }
}
check('head reflects at the left, right, top and bottom edges',
  ['left', 'right', 'top', 'bottom'].every((side) =>
    bounce[side].hits > 0 && bounce[side].reflected === bounce[side].hits));

/* ------------------------------------------------------------------------ *
 * 90-degree turns after 6-10s, hue drift, pause/resume, hidden page
 * ------------------------------------------------------------------------ */

for (let i = 41; i <= 300; i++) {
  env.runFrame(i * 100);
  points.push(posOf(a.head));
  colors.add(a.wrap.style.color);
}
check('positions remain in bounds through turns and bounces',
  points.every((p) => p && p.x >= 0 && p.x <= maxXA && p.y >= 0 && p.y <= maxYA));
let offEdgeTurns = 0;
for (let i = 2; i < points.length; i++) {
  const prev = points[i - 2];
  const cur = points[i - 1];
  const next = points[i];
  const dxPrev = cur.x - prev.x;
  const dxNext = next.x - cur.x;
  const dyPrev = cur.y - prev.y;
  const dyNext = next.y - cur.y;
  if (dxPrev !== 0 && dxNext !== 0 && Math.sign(dxPrev) !== Math.sign(dxNext)
      && cur.x !== 0 && cur.x !== maxXA) offEdgeTurns++;
  if (dyPrev !== 0 && dyNext !== 0 && Math.sign(dyPrev) !== Math.sign(dyNext)
      && cur.y !== 0 && cur.y !== maxYA) offEdgeTurns++;
}
check('a 90-degree turn happens away from the edges after ~6-10s', offEdgeTurns > 0);
const allRgb = [...colors].map(rgbOf);
check('hue drifts over time and every sampled colour stays <= 0.85 sRGB',
  colors.size > 3 && allRgb.every((rgb) => rgb && Math.max(...rgb) <= 216));

/* Pause/resume is per output: DP-1 stops while DP-3 keeps stepping. */
const beforePauseA = posOf(a.head);
const beforePauseB = posOf(b.head);
desc.pause({ root: rootA });
check('pause cancels the pending animation frame for that output',
  env.rafQueue.size === 1);
env.runFrame(30100);
env.runFrame(30200);
const duringPauseA = posOf(a.head);
const duringPauseB = posOf(b.head);
check('a paused output stays still while the other output continues',
  duringPauseA.x === beforePauseA.x && duringPauseA.y === beforePauseA.y
    && (duringPauseB.x !== beforePauseB.x || duringPauseB.y !== beforePauseB.y));
desc.resume({ root: rootA });
check('resume schedules the loop again', env.rafQueue.size === 2);
env.runFrame(30300); // first frame after resume re-anchors the clock
const resumedInit = posOf(a.head);
check('resume does not jump the snake on the first frame',
  resumedInit.x === duringPauseA.x && resumedInit.y === duringPauseA.y);
env.runFrame(30400);
const resumedStep = posOf(a.head);
check('resume restarts stepping from where it paused',
  resumedStep.x !== resumedInit.x || resumedStep.y !== resumedInit.y);

/* Hidden page: ticks return without stepping or drawing. */
env.document.hidden = true;
const hiddenBefore = posOf(a.head);
env.runFrame(30500);
env.runFrame(30600);
const hiddenDuring = posOf(a.head);
check('a hidden page skips stepping', hiddenDuring.x === hiddenBefore.x
  && hiddenDuring.y === hiddenBefore.y);
env.document.hidden = false;
env.runFrame(30700); // re-anchor clock
env.runFrame(30800);
const afterHidden = posOf(a.head);
check('motion resumes when the page becomes visible',
  afterHidden.x !== hiddenDuring.x || afterHidden.y !== hiddenDuring.y);

/* ------------------------------------------------------------------------ *
 * Options defaults and clamping
 * ------------------------------------------------------------------------ */

function inspect(options, viewport = { width: 280, height: 210 }) {
  const own = createEnvironment();
  const root = own.makeRoot('DP-1', viewport.width, viewport.height);
  own.descriptor.apply({ root, options });
  return { env: own, root, ...tree(root) };
}

const defaults = inspect(undefined);
check('missing options fall back to the documented defaults',
  defaults.head.style.width === '14px'
    && defaults.body.length === 23 && defaults.trail.length === 5
    && parseFloat(defaults.head.style.opacity) === 1);

const malformed = inspect({ palette: 42, speed: 'fast', length: null, cell: NaN, intensity: Infinity });
check('malformed option values fall back to the documented defaults',
  malformed.head.style.width === '14px'
    && malformed.body.length === 23 && malformed.trail.length === 5
    && parseFloat(malformed.head.style.opacity) === 1
    && malformed.wrap.style.color === defaults.wrap.style.color);
const badOptions = inspect('not-an-object');
check('a non-object options value still applies the defaults',
  badOptions.head.style.width === '14px' && badOptions.body.length === 23);

const low = inspect({ palette: 'bogus', speed: 0, length: 1, cell: 1, intensity: 9 });
check('options clamp to their minimum bounds',
  low.head.style.width === '6px' && low.body.length === 5
    && low.trail.length === 5 && parseFloat(low.head.style.opacity) === 1);
check('unknown palette falls back to dragon',
  low.wrap.style.color === defaults.wrap.style.color);

const high = inspect({ palette: 'ice', speed: 999, length: 999, cell: 999, intensity: 0.5 });
check('options clamp to their maximum bounds',
  high.head.style.width === '28px' && high.body.length === 47
    && high.trail.length === 5 && parseFloat(high.head.style.opacity) === 0.5
    && high.body[0].style.borderWidth === '2px');
low.env.runFrame(0);
const lowStart = posOf(low.head);
for (let i = 1; i <= 5; i++) low.env.runFrame(i * 100);
const lowEnd = posOf(low.head);
check('speed clamped to a positive minimum still steps',
  !!lowStart && !!lowEnd && (lowEnd.x !== lowStart.x || lowEnd.y !== lowStart.y));

const fast = inspect({ speed: 999 }, { width: 1400, height: 1400 });
fast.env.runFrame(0);
const fastStart = posOf(fast.head);
fast.env.runFrame(100);
const fastEnd = posOf(fast.head);
check('speed clamped to a maximum takes multiple grid steps per frame',
  Math.abs(fastEnd.x - fastStart.x) >= CELL * 2
    && Math.abs(fastEnd.y - fastStart.y) >= CELL * 2);

const palettes = ['dragon', 'orchid', 'ice', 'ember', 'mono'];
const palettePeaks = palettes.map((palette) => {
  const p = inspect({ palette });
  const rgb = rgbOf(p.wrap.style.color);
  return rgb ? Math.max(...rgb) : 999;
});
check('all five palettes render with every channel <= 216 (0.847 sRGB)',
  palettePeaks.every((peak) => peak <= 216));
const dragonColor = inspect({ palette: 'dragon' }).wrap.style.color;
const iceColor = inspect({ palette: 'ice' }).wrap.style.color;
check('palette choice changes the accent colour', dragonColor !== iceColor);

/* Viewport resize: the bound becomes the new grid and the snake stays inside. */
const resizedEnv = createEnvironment();
const rootS = resizedEnv.makeRoot('DP-1', 280, 210);
resizedEnv.descriptor.apply({ root: rootS, options: {} });
resizedEnv.runFrame(0);
const sTree = tree(rootS);
rootS.clientWidth = 140;
rootS.clientHeight = 98;
for (const listener of resizedEnv.windowListeners.resize ?? []) listener({});
let withinResize = true;
for (let i = 1; i <= 20; i++) {
  if (i > 1) resizedEnv.runFrame(i * 100);
  const p = posOf(sTree.head);
  if (!p || p.x < 0 || p.x > 9 * CELL || p.y < 0 || p.y > 6 * CELL) withinResize = false;
}
check('resizing the output refits the snake to the new bounds', withinResize);
resizedEnv.descriptor.clear({ root: rootS });

/* A viewport smaller than one cell still renders and stays at the origin. */
const tinyEnv = createEnvironment();
const rootT = tinyEnv.makeRoot('DP-1', 5, 5);
tinyEnv.descriptor.apply({ root: rootT, options: {} });
tinyEnv.runFrame(0);
const tinyTree = tree(rootT);
let tinyOk = true;
for (let i = 1; i <= 5; i++) {
  tinyEnv.runFrame(i * 100);
  const p = posOf(tinyTree.head);
  if (!p || p.x !== 0 || p.y !== 0) tinyOk = false;
}
check('a viewport smaller than one cell clamps the head at the origin instead of escaping',
  tinyTree.head && tinyOk);
tinyEnv.descriptor.clear({ root: rootT });

/* ------------------------------------------------------------------------ *
 * Reduced motion: dim static frame, no animation loop
 * ------------------------------------------------------------------------ */

const reduced = createEnvironment({ reducedMotion: true });
const rootR = reduced.makeRoot('DP-1', 280, 210);
reduced.descriptor.apply({ root: rootR, options: {} });
const r = tree(rootR);
check('prefers-reduced-motion starts no rAF loop', reduced.rafQueue.size === 0);
check('prefers-reduced-motion holds a dim static frame',
  r.head && parseFloat(r.head.style.opacity) <= 0.35
    && r.body.length > 0
    && r.body.every((el) => parseFloat(el.style.opacity) <= 0.35)
    && !!posOf(r.head));
const reducedBefore = posOf(r.head);
reduced.runFrame(1000);
check('the reduced-motion frame does not move',
  posOf(r.head).x === reducedBefore.x && posOf(r.head).y === reducedBefore.y);
reduced.descriptor.clear({ root: rootR });
check('clearing the reduced-motion output removes its DOM and style',
  findById(rootR, 'wallpaper-oled-snake-root-DP-1') === null
    && reduced.head.children.length === 0
    && !rootR.classList.contains('wallpaper-oled-snake-DP-1'));

/* ------------------------------------------------------------------------ *
 * Clear: elements, styles, classes, listeners and the rAF loop go away
 * ------------------------------------------------------------------------ */

const staleHeadA = a.head;
const staleTransformA = staleHeadA.style.transform;
const staleHeadB = b.head;
desc.clear({ root: rootA });
check('clear removes the output class, wrap and stylesheet',
  !rootA.classList.contains('wallpaper-oled-snake-DP-1')
    && findById(rootA, 'wallpaper-oled-snake-root-DP-1') === null
    && rootA.children.length === 0
    && findById(env.head, 'wallpaper-oled-snake-style-DP-1') === null
    && findById(env.head, 'wallpaper-oled-snake-style-DP-3') !== null);
check('clear cancels that output\'s rAF callback and leaves the other one',
  env.rafQueue.size === 1 && env.windowListeners.resize?.size === 1);
env.runFrame(30900);
check('a cleared output is no longer stepped',
  staleHeadA.style.transform === staleTransformA
    && findById(rootB, 'wallpaper-oled-snake-root-DP-3') !== null);
const staleTransformB = staleHeadB.style.transform;
desc.clear({ root: rootB });
check('clearing the last output removes its class, wrap and style',
  !rootB.classList.contains('wallpaper-oled-snake-DP-3')
    && rootB.children.length === 0
    && findById(env.head, 'wallpaper-oled-snake-style-DP-3') === null);
check('clearing every output removes listeners and leaves no rAF loop',
  env.rafQueue.size === 0
    && (env.windowListeners.resize?.size ?? 0) === 0
    && env.mediaListeners.size === 0);
env.runFrame(31000);
check('cleared elements are never touched again',
  staleHeadB.style.transform === staleTransformB);

console.log(`${failures === 0 ? 'ok   ' : 'not ok'} ${failures} failure(s)`);
process.exit(failures === 0 ? 0 : 1);
