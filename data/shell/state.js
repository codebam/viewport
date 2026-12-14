/* SPDX-License-Identifier: MIT
 *
 * Shell state, and the bridge to the compositor.
 *
 * Everything below is read and written from every other file: this is a set of
 * ordered classic scripts sharing one global scope, not modules, so a binding
 * declared here is the same binding there. Loaded first because the rest is
 * declarations and these are the values they act on.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */
const bridge = window.webkit?.messageHandlers?.viewport;

const I32_MIN = -2147483648;
const I32_MAX = 2147483647;

function snapI32(value) {
  if (!Number.isFinite(value)) return null;
  const clamped = Math.max(I32_MIN, Math.min(I32_MAX, Math.round(value)));
  return clamped === 0 ? 0 : clamped;
}

function edgeSnapRect(left, top, width, height) {
  /* The span is read off the snapped edges, so a far edge that clamps shrinks
     the rect to what fits. The origin must not clamp, though: an origin past
     the i32 edge would snap onto the corner and report a fabricated
     zero-sized rect there, indistinguishable from a real one at the corner.
     A rect pushed wholly past the edge is not drawn anywhere, so it is
     dropped instead — callers already treat null as "nothing here". */
  if (!Number.isFinite(left) || !Number.isFinite(top)
      || !Number.isFinite(width) || !Number.isFinite(height)) {
    return null;
  }
  if (Math.round(left) < I32_MIN || Math.round(left) > I32_MAX
      || Math.round(top) < I32_MIN || Math.round(top) > I32_MAX) {
    return null;
  }
  const x = snapI32(left);
  const y = snapI32(top);
  const right = snapI32(left + width);
  const bottom = snapI32(top + height);
  if (x === null || y === null || right === null || bottom === null) return null;
  const w = snapI32(right - x);
  const h = snapI32(bottom - y);
  if (w === null || h === null) return null;
  return { x, y, width: w, height: h };
}

function sanitizeWireRect(rect, minSize = 1) {
  if (!rect || typeof rect !== 'object') return null;
  const x = snapI32(rect.x);
  const y = snapI32(rect.y);
  const width = snapI32(rect.width);
  const height = snapI32(rect.height);
  if (x === null || y === null || width === null || height === null
      || width < minSize || height < minSize) {
    return null;
  }
  return { ...rect, x, y, width, height };
}

function sanitizePartialWireRect(rect, minSize = 0) {
  if (!rect || typeof rect !== 'object') return null;
  const out = { ...rect };
  for (const field of ['x', 'y', 'width', 'height']) {
    if (out[field] === undefined) continue;
    const snapped = snapI32(out[field]);
    if (snapped === null) return null;
    if ((field === 'width' || field === 'height') && snapped < minSize) return null;
    out[field] = snapped;
  }
  return out;
}

function sanitizeOutboundMessage(message) {
  if (!message || typeof message !== 'object') return message;
  if (message.type === 'screencast.rect') {
    return sanitizeWireRect(message, 0);
  }
  if (message.type === 'view.layout') {
    const clean = sanitizeWireRect(message, 1);
    if (!clean) return null;
    if (clean.scale !== undefined && (!Number.isFinite(clean.scale) || clean.scale <= 0)) {
      return null;
    }
    if (clean.clip) {
      const clip = sanitizePartialWireRect(clean.clip, 0);
      if (clip) clean.clip = clip;
      else delete clean.clip;
    }
    if (clean.frame) {
      const frame = sanitizePartialWireRect(clean.frame, 1);
      if (frame) clean.frame = frame;
      else delete clean.frame;
    }
    return clean;
  }
  if (message.type === 'view.opacity') {
    const opacity = Number(message.opacity);
    if (!Number.isFinite(opacity)) return null;
    const clamped = Math.max(0, Math.min(1, opacity));
    return { ...message, opacity: clamped === 0 ? 0 : clamped };
  }
  if (message.type === 'view.opacity_rule') {
    const opacity = Number(message.opacity);
    if (!Number.isFinite(opacity) || opacity < 0) return null;
    return { ...message, opacity: opacity === 0 ? 0 : opacity };
  }
  if (message.type === 'shell.overlay' && Array.isArray(message.rects)) {
    return {
      ...message,
      rects: message.rects.map((r) => sanitizeWireRect(r, 1)).filter(Boolean),
    };
  }
  if (message.type === 'tray.activate') {
    const x = snapI32(message.x);
    const y = snapI32(message.y);
    if (x === null || y === null) return null;
    return { ...message, x, y };
  }
  return message;
}

function send(message) {
  const safe = sanitizeOutboundMessage(message);
  if (!safe) return;
  if (!bridge) {
    console.warn('not running under viewport:', safe);
    return;
  }
  /* The handler is the shell's only way out, and a throwing one — a torn-down
     web view, a handler unregistered mid-send — must not take the caller with
     it: `send` is called from layout paths all over the shell, and one failed
     message there would wedge the render that asked for it. Warn and drop,
     exactly as the no-bridge path above drops. */
  try {
    bridge.postMessage(JSON.stringify(safe));
  } catch (err) {
    console.warn('viewport bridge send failed:', err, safe);
  }
}

/* ------------------------------------------------------------------------
 * Configuration
 * --------------------------------------------------------------------- */

const MAX_WORKSPACES = 512;
const MAX_WORKSPACE_ID = 0xffffffff;

/* Numbered workspace identity is separate from its tree: an empty workspace
 * created by an external bar still exists, has a name, and survives a session.
 * The traditional nine are present from the start; larger numbers are made on
 * demand by commands, rules, config and ext-workspace-v1. */
const workspaceCatalog = new Map(); // number -> display name

/* Validated config policy, keyed by workspace number. Declared before
 * `ensureWorkspace` because a freshly created workspace reads its
 * `default_name` and `on_created_empty` from here. The rest of the fields are
 * the layout policy the other callers read. */
const workspaceRules = new Map(); // number -> { output, layout, tiling_mode, gaps, ... }

function validWorkspaceId(value) {
  return Number.isInteger(value) && value >= 1 && value <= MAX_WORKSPACE_ID;
}

/* True while restoreSession is rebuilding the previous page's workspaces.
 * A workspace named by the session file is a place the desktop had, not a
 * switch the user just made, so `on_created_empty` must not run for it — the
 * same reason a rule for a workspace nobody visits starts nothing. */
let restoringSession = false;

function ensureWorkspace(value, name = null) {
  const n = Number(value);
  if (!validWorkspaceId(n)) return null;
  const created = !workspaceCatalog.has(n);
  if (created) {
    if (workspaceCatalog.size >= MAX_WORKSPACES) return null;
    workspaceCatalog.set(n, String(n));
  }
  if (typeof name === 'string' && name.trim() !== '') {
    workspaceCatalog.set(n, name.trim());
  } else if (created) {
    /* Hyprland's `default_name`: only a workspace that did not already have a
       name takes it, because a name from the session file or a command is
       somebody saying what the workspace is. */
    const rule = workspaceRules.get(n);
    if (typeof rule?.default_name === 'string' && rule.default_name.trim() !== '') {
      workspaceCatalog.set(n, rule.default_name.trim());
    }
  }
  if (created && !restoringSession) {
    /* Hyprland's `on-created-empty`. A ruled workspace is not made until
       something asks for it — see applyWorkspaceRules — so this is the moment
       a switch first brings it into being, and it is empty by definition
       because the window that would fill it has not arrived yet. A workspace
       made while a session file is being restored is not that moment. */
    const rule = workspaceRules.get(n);
    if (typeof rule?.on_created_empty === 'string'
        && rule.on_created_empty.trim() !== '') {
      send({ type: 'shell.exec', command: rule.on_created_empty.trim() });
    }
  }
  return n;
}

function sortedWorkspaceIds() {
  return [...workspaceCatalog.keys()].sort((a, b) => a - b);
}

function nextWorkspaceId() {
  if (workspaceCatalog.size >= MAX_WORKSPACES) return null;
  let n = 1;
  while (workspaceCatalog.has(n)) n++;
  return validWorkspaceId(n) ? n : null;
}

for (let n = 1; n <= 9; n++) ensureWorkspace(n);

/* ------------------------------------------------------------------------
 * Session
 *
 * Restarting the compositor kills every client with it, so nothing here
 * preserves processes — it preserves *places*. The tree is written down with
 * each window replaced by the application that was in it, and as those
 * applications come back they are put into the slot they left rather than
 * appended wherever there is room.
 *
 * A slot is an ordinary leaf whose id is negative: no real view ever has one,
 * so everything that walks the tree skips it (views.get returns undefined and
 * the renderers already drop leaves with no view). That means the structure,
 * the column widths and the weights all survive without a parallel
 * representation to keep in step.
 * --------------------------------------------------------------------- */

/* How long an unclaimed slot is held before the layout gives up on it. Long
 * enough for a slow application — a browser restoring its own session — and
 * short enough that a workspace is not permanently shaped around something
 * that is never coming back. */
const SLOT_TIMEOUT_MS = 45_000;

let nextSlotId = -1;
let slotsPending = 0;
/* Places kept for floating windows. Not slots in the tree — a floating window
 * has no position in it — so they are held separately and matched the same
 * way, by application. */
let floatSlots = [];

/* Which workspace a monitor starts on, by output name. Anything unlisted gets
 * the lowest workspace not already on screen. */
const OUTPUT_WORKSPACE = {
  'DP-1': 1,  // left
  'DP-3': 9,  // right
};

/* ------------------------------------------------------------------------
 * State
 * --------------------------------------------------------------------- */

const outputs = new Map(); // name -> desktop elements + workspace + barHidden
/* Which workspace each output name was last showing, across the output record
 * rather than on it. A DisplayPort connector drops and reconnects on every
 * wake (docs/ipc.md), so the record is deleted and made again while the name —
 * and the desk behind it — is the same monitor. Without this a reconnected
 * screen starts on the configured workspace and the arrangement it was showing
 * is hosted by nobody; the next save then writes that reset into the file. */
const rememberedOutputWorkspaces = new Map(); // name -> workspace
const physicalOutputs = new Map(); // name -> physical head info, including mirrors/off
/* The film currently set as the wallpaper, or null when there is not one.
 * The media element is per output, but the setting is one value, so it lives
 * here where a desktop created by a later output.layout can be given it. */
let wallpaperVideoSrc = null;

/* How the bar behaves, from the config file: 'visible' always, 'hidden' never,
   or 'auto', which reveals it only while Mod4 is held. 'auto' exists for OLED
   panels, where a bar in the same pixels for hours is the thing that burns in. */
let barMode = 'visible';
/* Whether the floating `auto` bar asks the compositor to blur the windows
   behind it. From `bar_blur` in the config file; absent is on, which is the
   glass the bar has always been. Only the floating bar reads it — a docked or
   hidden bar has nothing under it to blur. */
let barBlur = true;
let logoHeld = false;
/* Every open window. This is the only structure keyed by view id: anything
 * else a window needs is a field on its record, so dropping the record drops
 * the window entirely and there is nothing to keep in step by hand. */
const views = new Map();
// id -> { el, viewport, title, app_id, tag, box, naturalWidth, naturalHeight,
//         floating, special, specialOutput, specialHidden, overview }
const workspaces = new Map(); // number -> tiling tree root

/* Which monitor each workspace was last shown on. Nothing in the shell needs
 * it — a workspace goes wherever it is asked for — but `ext-workspace-v1` puts
 * every workspace in the group of an output, and a workspace nobody is
 * currently showing still has to say which screen it belongs to or an outside
 * bar has nowhere to draw it. Remembering where it was last is the only answer
 * that does not move it about while nobody is looking. */
const workspaceHomes = new Map(); // number -> output name
/* Changes made by layout commands. Runtime entries are separate from
 * `workspaceRules` so a config reload changes defaults without erasing choices
 * made in this session; both are resolved by workspace at use sites. */
const workspaceRuntime = new Map(); // number -> { layout, tiling_mode }
let renderingWorkspace = null;

/* Floating windows sit outside the tiling tree entirely: they keep their own
 * position and size and overlap whatever is tiled underneath. Dialogs land here
 * automatically because tiling them squeezes the window they belong to, and the
 * dialog itself usually cannot be resized to fill the slot it was given.
 *
 * That rect lives on the window's own record as `view.floating`, null when the
 * window is tiled. It was a second Map keyed by view id, which meant every
 * place a window went away had to remember to delete from both. */

function floatingOf(id) {
  return views.get(id)?.floating ?? null;
}

function isFloating(id) {
  return floatingOf(id) !== null;
}

/* Every floating window, as [id, rect, view]. Yields nothing for a window that
 * has no record, so callers do not have to check for one. */
function* floatingEntries() {
  for (const [id, view] of views) {
    if (view.floating && !view.special) yield [id, view.floating, view];
  }
}

function* specialEntries() {
  for (const [id, view] of views) {
    if (view.floating && view.special) yield [id, view.floating, view];
  }
}

let focusedId = null;
let selectedContainer = null;
const selectedIds = new Set();

function clearSelection() {
  selectedContainer = null;
  selectedIds.clear();
}

let activeOutput = null;
/* Direction the next new window splits in, like sway's splith/splitv. */
let pendingSplit = 'horizontal';
/* Fullscreen is per workspace, not per session: a workspace lives on one
 * monitor at a time, so two monitors can each have something fullscreen and
 * neither cancels the other. A single global here meant fullscreening on the
 * second monitor silently un-fullscreened the first. */
const fullscreens = new Map(); // workspace -> view id
const maximized = new Map(); // workspace -> view id
let lastStatus = {};
let statusOsdTimer = null;
let statusOsdOutput = null;
/* Authenticated AI usage is fetched by the compositor. Keys are provider names;
 * bearer credentials never enter this page. */
let aiUsage = new Map();
let aiAuth = new Map();
/* The system tray, as the compositor last sent it: one entry per registered
 * StatusNotifierItem. A snapshot rather than a list this shell maintains —
 * every tray.update replaces it whole, which is why nothing here reconciles
 * adds against removes. */
let trayItems = [];
/* The tray item whose menu is open, or null. The menu itself is drawn from
 * what the compositor sent and lives in the DOM; this is only what a click has
 * to name to send an answer back. */
let trayMenuOpen = null;
/* What is playing, as the compositor last read it off MPRIS, or null when
 * nothing is. Only sent while a media widget is on the bar — a desktop without
 * one does not follow the session's players at all. */
let mprisPlayer = null;
/* Battery, lid and profiles, as the compositor last read them off UPower,
 * or null when nothing has arrived. Only sent while a battery widget is
 * on the bar — lid policy can still run without one. */
let powerState = null;
let powerOpen = false;
/* The wireless radio and the Bluetooth adapter, as the compositor last read
 * them off NetworkManager and BlueZ, and whether either picker is on screen.
 * Both are null until a picker has been opened once: neither daemon is talked
 * to at all until something asks, because a scan is a radio transmitting. */
let networkState = null;
let networkOpen = false;
/* The network the passphrase box is open for, or null when it is not. One at a
 * time — it is a box under one row, not a dialog — and the name is what the
 * answer is sent back with. */
let networkAsking = null;
let bluetoothState = null;
let bluetoothOpen = false;
/* The settings panel: whether it is on screen, which window had the keyboard
 * before it took it, whether a display change is waiting to be confirmed, and
 * where the last save went (null when there has not been one this opening).
 *
 * The panel keeps no copy of any setting. Everything it draws comes out of
 * `shellConfig` and the outputs map below, so a value it has just sent is not
 * shown until the compositor has echoed it back — see settings.js for why. */
let settingsOpen = false;
let settingsRestoreId = null;
let settingsConfirming = false;
let settingsSaved = null;
/* Why the last thing the panel asked for did not happen, in the compositor's
 * words, or null when it has not been refused. It carries the `error` context
 * (`config.save`, `output.configure`, `config.wallpaper`) so the footer can
 * say "Not saved" for a file that was not written and "Not applied" for a
 * change the compositor refused. Kept apart from settingsSaved so a refusal
 * cannot be drawn as the standing "not saved yet" hint — somebody reading
 * that walks away believing the settings are on disk. */
let settingsSaveError = null;
/* The last `config` event, whole.
 *
 * Every other consumer of that message pulls out the one field it cares about
 * and lands it somewhere — a CSS custom property, a class on the document, a
 * variable here — which is right for the things that are *applied*. The
 * settings panel needs the opposite: the values as the compositor last stated
 * them, so it can draw a switch in the position it is really in rather than in
 * the position the page happens to have rendered. Reading them back out of the
 * stylesheet would be a parser nobody needs, and would answer with the
 * shell's fallback where the compositor said nothing. */
let shellConfig = {};
/* The clipboard history, as the compositor last sent it, and whether the
 * picker is on screen. The entries are kept whether or not it is open, because
 * they arrive on every copy and the picker opens without waiting for one. */
let clipboardEntries = [];
let clipboardOpen = false;
/* What has been notified, as the compositor last sent it, and whether the
 * centre is on screen. Kept whether or not it is open, for the same reason the
 * clipboard's entries are: they arrive as things happen and the centre opens
 * without waiting for one. The list itself lives in the compositor — this is a
 * copy of what it last said, and a reload asks again. */
let notificationHistory = [];
let notificationCentreOpen = false;
/* Manual DND belongs to this shell session. Screencast activity is sent by the
 * compositor, which owns the streams; picker visibility is not activity. */
let notificationDndManual = false;
let screencastActive = false;
/* How the bar's clock is written, from the config file's `clock` block, and
 * the calendar hanging under it. See calendar.js, which owns both — the grid
 * and the module above it have to agree about the locale or the desk is
 * reading a German month under an American date.
 *
 * All three null is the default and the common case: the locale the engine
 * runs under, the hour that locale writes, and the shape the shell ships. A
 * locale here has already been checked against `Intl` — a tag nothing can
 * parse never reaches this. */
let clockConfig = { locale: null, hour12: null, format: null };
/* Whether the calendar is on screen, which month it is showing (null is
 * whichever month today is in, so an opened-and-closed calendar always comes
 * back on today rather than where it was left three months ago), the element
 * it hangs from, and the day it was drawn for — a calendar left open overnight
 * would otherwise go on marking yesterday. */
let calendarOpen = false;
let calendarMonth = null;
let calendarAnchor = null;
let calendarDrawnDay = '';
let currentMode = 'default';
/* The layout models the shell implements. Set by the compositor from the
 * config file, and switched at runtime with `shell layout.model`.
 *
 *   tiling     i3-style splits — tiling.js
 *   scrolling  niri's endless strip of columns — scrolling.js
 *   solar      one window in the middle, the rest in orbit — solar.js
 *   matrix     the focused window large, the focus history halving away
 *              beside it — matrix.js
 *   canvas     an unbounded plane per workspace, panned and zoomed —
 *              canvas.js
 *
 * Extensions append themselves through registerLayout(), after their explicit
 * scripts have loaded and before the compositor replays any windows. */
const BUILTIN_LAYOUT_MODES = ['tiling', 'scrolling', 'solar', 'matrix', 'canvas'];
const LAYOUT_MODES = [...BUILTIN_LAYOUT_MODES];
const layoutRegistry = new Map();
const layoutSources = new Map();

function validLayoutDescriptor(name, descriptor) {
  return typeof name === 'string' && /^[A-Za-z0-9_-]+$/.test(name)
    && descriptor && typeof descriptor.render === 'function'
    && typeof descriptor.clear === 'function';
}

/* Shared registration guard for all four extension families (layout, widget,
 * wallpaper, notification). The load that fetched this script stamped it with
 * the name it was asked to provide and the generation in flight; a script that
 * registers a different name, or that finishes only after a newer config has
 * bumped the generation, is refused. One name has one owner for the life of
 * the page, so duplicate registrations throw instead of silently taking over. */
function commitExtensionRegistration(kind, name, descriptor, registry, generation) {
  const script = document.currentScript;
  const expectedName = script?.dataset?.[`${kind}Name`];
  if (expectedName) {
    if (expectedName !== name
        || Number(script.dataset[`${kind}Generation`]) !== generation) {
      throw new Error(`stale or mismatched ${kind} registration: ${name}`);
    }
  }
  if (registry.has(name)) throw new Error(`${kind} ${name} is already registered`);
  registry.set(name, Object.freeze({ ...descriptor, name }));
}

/* Public extension API. One name has one owner for the life of the page; in
 * particular, a local script cannot silently replace shipped policy. */
function registerLayout(name, descriptor) {
  if (!validLayoutDescriptor(name, descriptor)) {
    throw new TypeError('registerLayout requires a valid name and render/clear functions');
  }
  if (BUILTIN_LAYOUT_MODES.includes(name)) {
    throw new Error(`layout ${name} is built in and cannot be replaced`);
  }
  commitExtensionRegistration('layout', name, descriptor, layoutRegistry, layoutLoadGeneration);
  LAYOUT_MODES.push(name);
}

function registerBuiltinLayout(name, descriptor) {
  if (!BUILTIN_LAYOUT_MODES.includes(name) || !validLayoutDescriptor(name, descriptor)
      || layoutRegistry.has(name)) {
    throw new Error(`invalid built-in layout registration: ${name}`);
  }
  layoutRegistry.set(name, Object.freeze({ ...descriptor, name, builtin: true }));
}

/* The custom bar widgets a `widget_extensions` script may add, and the names
 * those scripts may not take. A widget is named where a bar item is placed;
 * the two lists are the widget kinds and the modules the bar already draws,
 * and their union is what an extension is forbidden to claim. `disk` sits in
 * both on purpose: the module that shows free space and the widget that shows
 * it are the same policy, and neither is up for replacement by a local file. */
const BUILTIN_WIDGET_NAMES = ['disk', 'weather', 'volume', 'mic', 'mpris', 'battery', 'ai'];
const BUILTIN_MODULE_NAMES = ['mode', 'tray', 'net', 'disk', 'cpu', 'load', 'memory', 'clock'];
const widgetRegistry = new Map();
const widgetSources = new Map();
/* The custom wallpapers a `wallpaper_extensions` script may add. A wallpaper
 * extension draws the desktop background itself (an animated CSS gradient,
 * say) instead of a picture/film/colour. It renders in the page, so it works
 * under every compositor renderer, Vulkan included. */
const wallpaperRegistry = new Map();
const wallpaperSources = new Map();

function validWidgetDescriptor(name, descriptor) {
  return typeof name === 'string' && /^[A-Za-z0-9_-]+$/.test(name)
    && descriptor && typeof descriptor.mount === 'function'
    && validOptionsSchema(descriptor.options);
}

/* Public extension API, the widget half of registerLayout. One name has one
 * owner for the life of the page: the `widget_extensions` manifest asks for a
 * fixed set of names, and a script that claims a name already taken is a
 * mistake worth a throw rather than a silent takeover. `mount` is the only
 * required member — a widget that draws once and never updates is legal, as is
 * one that owns its own children and has no tooltip. `update` and `destroy`
 * are optional and read by the bar's own lifecycle. */
function registerWidget(name, descriptor) {
  if (!validWidgetDescriptor(name, descriptor)) {
    throw new TypeError('registerWidget requires a valid name and a mount function');
  }
  if (BUILTIN_WIDGET_NAMES.includes(name) || BUILTIN_MODULE_NAMES.includes(name)) {
    throw new Error(`widget ${name} is built in and cannot be replaced`);
  }
  commitExtensionRegistration('widget', name, descriptor, widgetRegistry, widgetLoadGeneration);
}

/* An extension may declare its options so the settings panel can draw them as
 * real controls. The schema is an array of { key, type, ... } entries; absent
 * is fine (the extension just has no panel controls). A malformed schema is
 * refused at registration so a bad script cannot break the panel later. The
 * shape is shared by every extension family that carries options — wallpaper
 * and widget — so the panel reads them the same way.
 *
 * The numeric bounds are checked here as well as the key and type: a `NaN`
 * or string `min` made every `<`/`>` comparison false, silently disabling
 * the panel's refusal of out-of-range values, and a `step` of zero or less
 * cannot be stepped by at all. A `default` the entry itself would refuse is
 * a schema contradicting itself, so it is refused here too. `choice`
 * needs its list, and a type the panel does not draw is refused rather
 * than silently never appearing. */
function validOptionsSchema(options) {
  if (options === undefined) return true;
  if (!Array.isArray(options)) return false;
  return options.every((o) => o && typeof o.key === 'string' && o.key !== ''
    && typeof o.type === 'string' && validOptionEntry(o));
}

function validOptionEntry(o) {
  const finite = (v) => typeof v === 'number' && Number.isFinite(v);
  switch (o.type) {
    case 'number':
      if (o.min !== undefined && !finite(o.min)) return false;
      if (o.max !== undefined && !finite(o.max)) return false;
      if (o.min !== undefined && o.max !== undefined && o.min > o.max) {
        return false;
      }
      if (o.step !== undefined && !(finite(o.step) && o.step > 0)) return false;
      if (o.default !== undefined && !finite(o.default)) return false;
      if (o.default !== undefined) {
        if (o.min !== undefined && o.default < o.min) return false;
        if (o.max !== undefined && o.default > o.max) return false;
      }
      return true;
    case 'choice':
      if (!Array.isArray(o.choices) || o.choices.length === 0) return false;
      if (o.default !== undefined && !o.choices.includes(o.default)) {
        return false;
      }
      return true;
    case 'toggle':
      return o.default === undefined || typeof o.default === 'boolean';
    case 'text':
      return o.default === undefined || typeof o.default === 'string';
    default:
      return false;
  }
}

function validWallpaperDescriptor(name, descriptor) {
  return typeof name === 'string' && /^[A-Za-z0-9_-]+$/.test(name)
    && descriptor && typeof descriptor.apply === 'function'
    && validOptionsSchema(descriptor.options);
}

/* Public extension API, the wallpaper half of registerLayout / registerWidget.
 * One name has one owner for the life of the page. `apply` is the only required
 * member: it is handed `{ root, options }` — `root` is the document element the
 * wallpaper properties land on, `options` is whatever the config passed through
 * untouched — and draws the desktop background (typically by adding a class and
 * injecting its own stylesheet). `clear` is optional and is called when the
 * wallpaper is taken away, to undo whatever `apply` set up. */
function registerWallpaper(name, descriptor) {
  if (!validWallpaperDescriptor(name, descriptor)) {
    throw new TypeError('registerWallpaper requires a valid name and an apply function');
  }
  commitExtensionRegistration('wallpaper', name, descriptor, wallpaperRegistry, wallpaperLoadGeneration);
}

/* Notification extensions: the fourth member of the extension family (layout,
 * widget, wallpaper, notification). A script registers one descriptor that may
 * `filter` a notification (return false to keep its popup off screen) and/or
 * `render` it (customize the popup element the shell built). Both are optional,
 * but a descriptor with neither does nothing and is refused. The popup itself
 * is still the shell's — the extension decorates or suppresses it, it does not
 * replace the notification machinery. */
const notificationRegistry = new Map();
const notificationSources = new Map();

function validNotificationDescriptor(name, descriptor) {
  return typeof name === 'string' && /^[A-Za-z0-9_-]+$/.test(name)
    && descriptor
    && (typeof descriptor.filter === 'function' || typeof descriptor.render === 'function');
}

function registerNotification(name, descriptor) {
  if (!validNotificationDescriptor(name, descriptor)) {
    throw new TypeError('registerNotification requires a valid name and a filter or render function');
  }
  commitExtensionRegistration('notification', name, descriptor, notificationRegistry, notificationLoadGeneration);
}

let layoutMode = 'tiling';
/* How the tiling tree arranges itself: 'manual' is the splits you make, and
 * 'master-stack', 'spiral', 'bsp' and 'grid' derive the shape from which
 * windows are open. Only meaningful while layoutMode is 'tiling' — the
 * scrolling strip is its own model. See dynamic.js. */
let tilingMode = 'manual';

/* The animation a switch to this workspace runs, when its rule names one.
   Hyprland's per-workspace `animation`: the named style wins over the motion
   block's `workspaces` leaf for this workspace, and absent keeps the leaf. */
function workspaceAnimation(n) {
  const style = workspaceRule(n)?.animation;
  return typeof style === 'string' && style !== '' ? style : null;
}

/* The layout's own options for this workspace (Hyprland's `layout_opts`): a
   string map handed to the layout as `context.opts`, which is the hook a
   layout extension is configured through. A copy, so a layout that keeps or
   edits what it is given cannot change the config the shell holds. */
function workspaceLayoutOpts(n) {
  const opts = workspaceRule(n)?.layout_opts;
  if (!opts || typeof opts !== 'object' || Array.isArray(opts)) return {};
  const copy = {};
  for (const [key, value] of Object.entries(opts)) {
    if (typeof key === 'string' && key !== '' && typeof value === 'string') {
      copy[key] = value;
    }
  }
  return copy;
}

function workspaceRule(n) {
  return workspaceRules.get(n) ?? {};
}

function layoutModeOf(n = renderingWorkspace ?? activeWorkspace()) {
  return workspaceRuntime.get(n)?.layout ?? workspaceRule(n).layout ?? layoutMode;
}

function tilingModeOf(n = renderingWorkspace ?? activeWorkspace()) {
  return workspaceRuntime.get(n)?.tiling_mode
    ?? workspaceRule(n).tiling_mode ?? tilingMode;
}

function setWorkspaceRuntime(n, key, value) {
  const state = workspaceRuntime.get(n) ?? {};
  state[key] = value;
  workspaceRuntime.set(n, state);
  saveSession();
}
/* How a wallpaper picture is fitted to the screen. `fill` is the default and
 * is the absence of all four classes, so it is not in the list — what this is
 * for is taking the last one off when the mode changes. The names are stylix's
 * `imageScalingMode`, and the compositor holds the same list in config.rs. */
const WALLPAPER_MODES = ['fit', 'stretch', 'center', 'tile'];
/* Rules from the config file, applied to a window when it opens. Matched on
 * app_id, or on title where an application gives everything the same app_id. */
let windowRules = [];
/* Named rules that have been disabled at runtime. A rule with a `name` field
 * whose value is in this set is skipped by ruleFor. */
let disabledRuleNames = new Set();
/* Whether running off the end of the strip carries focus onto the next
 * monitor. From the config file; true unless it says otherwise, which is what
 * it has always done. The compositor honours the same setting for the tiling
 * layout, where it does the directional focus itself. */
let focusCrossesOutputs = true;
/* Notifications on screen, newest last. The compositor owns the D-Bus side and
 * hands them here; what they look like and how long they stay is the shell's.
 * Each entry carries the output its element was appended to, so drop and
 * report know which corner it belongs in. */
const notifications = new Map(); // id -> { el, timer, output }
/* Horizontal scroll offset per workspace, in pixels, for the scrolling layout.
 * Only ever adjusted to bring the focused column into view. */
const scrollOffsets = new Map();
/* While a three-finger swipe is in progress the strip follows the fingers
 * rather than the focused column, and the transition is off so it tracks them
 * exactly. Cleared on settle, when focus is moved to whichever column the
 * gesture landed on and the ordinary follow logic takes over again. */
let gestureWorkspace = null;
/* The compositor must decide ownership before the first update. This is the
 * last whole declaration sent to it, and the sequence whose ownership was
 * frozen when its begin arrived. */
let gestureCaptureDeclaration = '';
let liveGesture = null;
/* The workspace whose column edge is being dragged with the mouse, for the
 * same reason: renderStrip builds a new strip element every render, so the
 * class that turns the columns' transitions off has to be re-applied from
 * state rather than left on the element the mousedown happened to be on. */
let columnDragWorkspace = null;
/* The overview: every workspace at once, scaled down. Windows are drawn shrunk
 * by the compositor rather than resized, so no client is asked to relayout
 * itself into a thumbnail — which many would refuse anyway, having a minimum
 * size larger than one. */
let overviewActive = false;
/* What the overview does to a window — the scale it is drawn at, so
 * reportGeometry can undo it, and the thumbnail bounding it, so the clip comes
 * from that rather than from the whole output — lives on the window's own
 * record as `view.overview`, set by renderOverview and cleared by
 * clearOverviewState(). It was two Maps keyed by view id, which worked but had
 * to be kept in step with the view list by hand at three separate sites. */

/* Thumbnails by workspace, so a drag can find what it was released over. This
 * one stays a Map: it is keyed by workspace, not by window, so there is no view
 * record for it to live on. */
const overviewThumbs = new Map(); // workspace -> thumbnail element

/* Forget every window's overview state. Called when the overview closes and at
 * the top of each relayout that rebuilds it. */
function clearOverviewState() {
  for (const view of views.values()) view.overview = null;
  overviewThumbs.clear();
}

const outputsEl = document.getElementById('outputs');

/* What the shell has drawn that belongs above the windows.
 *
 * The shell is one buffer *under* the clients, so anything it draws over a
 * window is behind it — a notification arrived, was drawn, and was covered by
 * whatever happened to be open. Naming the rectangles lets the compositor draw
 * this same buffer again, cropped to each, in front.
 *
 * Keyed by what put it there, so a notification and the screen-share chooser
 * can both float without either forgetting the other. One name may carry
 * several rectangles — the notifications column is one card per message with a
 * gap between them, and a single rectangle around the column is a rectangle
 * around the gaps too, which the compositor fills by drawing the page there:
 * the desktop's own wallpaper, in front of whatever window is behind the
 * column. So what is measured is the cards. */
const overlays = new Map();

/* `passthrough` names a rectangle that is drawn in front but does not take the
   pointer. The default is the other way round, and has to be: a notification
   over a window is visible, so a click on it belongs to the notification and
   not to whatever it covers.

   The bar under 'auto' is the exception, and the reason this option exists. It
   is on screen only while Mod4 is held — and Mod4 is the modifier every window
   gesture is on, so a bar that took the pointer took every Mod4+click and
   Mod4+drag in the strip it floats over. A window dragged up under it could
   not be focused, moved or resized again, and the click panned the canvas
   instead, because the compositor read it as a click on the desktop. Nothing
   is lost by declining: while the bar is visible Mod4 is down, and the
   compositor keeps those clicks for the gesture rather than forwarding them
   here.

   `keepFocus` is the third kind: a rectangle that is there to be pressed and
   must leave the keyboard alone. The on-screen keyboard is why. Its keys are
   typed into whatever holds the keyboard at the moment, so a press that took
   the keyboard for the page would type into the page — and would cancel the
   text-input the very keyboard on screen is raised for. Every other overlay
   takes the keyboard on a press, which is what makes a click in the
   launcher's input mean typing.

   The target is one element or a list of them. A list is drawn as one
   rectangle per element — the notifications column is cards with gaps between
   them; see `overlays` for what a rectangle around the gaps costs. */
function setOverlay(name, target, { passthrough = false, blur = false, keepFocus = false } = {}) {
  const elements = Array.isArray(target) ? target : (target ? [target] : []);
  const rects = elements
    .map((el) => overlayRect(el, { passthrough, blur, keepFocus }))
    .filter(Boolean);
  if (rects.length === 0) {
    if (!overlays.delete(name)) return;
  } else {
    const previous = overlays.get(name);
    if (previous && sameOverlayRects(previous, rects)) return;
    overlays.set(name, rects);
  }
  sendOverlays();
}

/* One element's rectangle, or nothing when it is not there, is hidden, or has
   collapsed to no size — the cases that mean it draws nothing. */
function overlayRect(el, { passthrough = false, blur = false, keepFocus = false } = {}) {
  if (!el || el.hidden || el.isConnected === false) return null;
  const rect = el.getBoundingClientRect?.();
  if (!rect || !Number.isFinite(rect.left) || !Number.isFinite(rect.top)
      || !Number.isFinite(rect.width) || !Number.isFinite(rect.height)) {
    return null;
  }
  const snapped = edgeSnapRect(rect.left, rect.top, rect.width, rect.height);
  if (!snapped || snapped.width < 1 || snapped.height < 1) return null;
  return {
    x: snapped.x,
    y: snapped.y,
    width: snapped.width,
    height: snapped.height,
    passthrough,
    keep_focus: keepFocus,
    /* The compositor blurs the windows behind this rectangle before drawing
       the page's own pixels over it — the shell's half of
       `ext-background-effect-v1`, which a page cannot ask for itself. */
    blur,
  };
}

function sameOverlayRects(one, other) {
  return one.length === other.length && one.every((rect, i) => {
    const them = other[i];
    return rect.x === them.x && rect.y === them.y
      && rect.width === them.width && rect.height === them.height
      && rect.passthrough === them.passthrough
      && rect.keep_focus === them.keep_focus
      && rect.blur === them.blur;
  });
}

/* Every rectangle, sent whole. The compositor keeps no list of its own, so a
   message that named one would take the others down. */
function sendOverlays() {
  send({ type: 'shell.overlay', rects: [...overlays.values()].flat() });
}

/* What an SSID is drawn as: the real name, minus the characters that would
 * make it lie about itself.
 *
 * An SSID is bytes on the wire and any of these is legal in one — it is the
 * drawing that lies, not the radio: a neighbour broadcasting a bidi
 * override draws the trusted name reordered, a zero-width character makes
 * a spoof compare visually equal to the real one, and a control character
 * draws as nothing or as a glyph that is not its sound. Stripped for
 * display only: the name a join is asked for (`send`) keeps its exact
 * characters, because that is what the compositor matches against the
 * radio's. Applied wherever an SSID is shown — the picker row, its spoken
 * name, the passphrase prompt and the bar tooltip — never to the wire. */
const SSID_SPOOF_RE =
  /[\u0000-\u001f\u007f-\u009f\u200b-\u200d\u202a-\u202e\u2066-\u2069\ufeff]/g;
function displaySsid(ssid) {
  return String(ssid ?? '').replace(SSID_SPOOF_RE, '');
}

/* Everything a departing monitor left in the map.
 *
 * The per-output rectangles are keyed `kind:name` — `notifications:DP-1`,
 * `bar:DP-1` — and every one of them is reported by walking the outputs that
 * exist. A monitor that goes takes its entry out of that walk, so whatever it
 * had floating at that moment is never revisited and never cleared: the
 * compositor keeps drawing that piece of shell over the windows for the rest
 * of the session, as a rectangle nothing on screen accounts for and nothing
 * can dismiss.
 *
 * This is not the rare case it sounds like. A DisplayPort monitor coming back
 * from DPMS drops and reconnects — see `scan_device` in udev.rs — so an output
 * disappears and reappears every time the screens wake, and a notification up
 * when they went to sleep is exactly the thing left behind. */
function dropOverlaysForOutput(name) {
  let changed = false;
  for (const key of [...overlays.keys()]) {
    if (key.endsWith(`:${name}`) && overlays.delete(key)) changed = true;
  }
  if (changed) sendOverlays();
}
const screencastEl = document.getElementById('screencast');
const anrEl = document.getElementById('anr');
const trayMenuEl = document.getElementById('tray-menu');
const clipboardEl = document.getElementById('clipboard');
const launcherEl = document.getElementById('launcher');
const notificationCentreEl = document.getElementById('notification-centre');
const powerEl = document.getElementById('power-picker');
const networkEl = document.getElementById('network-picker');
const bluetoothEl = document.getElementById('bluetooth-picker');
const calendarEl = document.getElementById('calendar');
const settingsEl = document.getElementById('settings');
const oskEl = document.getElementById('osk');
const lockEl = document.getElementById('lock');
const desktopTemplate = document.getElementById('desktop-template');
const windowTemplate = document.getElementById('window-template');
