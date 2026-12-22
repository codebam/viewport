/* SPDX-License-Identifier: MIT
 *
 * The status bar.
 *
 * Split in two on purpose. The chrome — workspace buttons and the taskbar —
 * is rebuilt only when the window list changes; the modules are strings
 * reassigned only when they differ. A status sample now arrives only when a
 * displayed value moves, plus a heartbeat for a shell that has just started,
 * and every shell repaint is a composited frame, so redrawing a CPU percentage
 * must not cost the whole desktop a frame.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */
/* ------------------------------------------------------------------------
 * Bar
 * --------------------------------------------------------------------- */

function formatBytes(n) {
  if (!Number.isFinite(n) || n <= 0) return '0B';
  const units = ['B', 'K', 'M', 'G', 'T'];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return `${n < 10 ? n.toFixed(1) : Math.round(n)}${units[i]}`;
}

/* The bar is drawn in two halves, because they change at wildly different
 * rates and cost wildly different amounts.
 *
 * The chrome — workspace buttons and taskbar — is updated in place by
 * syncButtons() below. It only ever changes when the window list, the
 * workspace set or the focus moves, all of which already go through a
 * relayout.
 *
 * The modules are a mode label and six status strings, redrawn whenever the
 * compositor publishes a sample — now only when something drawn actually
 * changed, plus a heartbeat, so an idle machine no longer gets a sample every
 * two seconds at all. Redrawing the chrome to keep them current was the same
 * waste 95f625c took off the clock tick: every shell repaint is a composited
 * frame, and an idle machine was painting the whole desktop every two seconds
 * to move a CPU percentage. status.update calls renderBarModules() alone, and
 * it assigns only what actually differs, so the common tick touches no DOM at
 * all. */
function renderBar(name) {
  renderBarChrome(name);
  renderBarModules(name);
  /* A layout render is where a bar can appear, disappear or change what it
     carries, and neither periodic job has anything to do while its bar is off
     screen. Re-evaluate both here; a visible bar whose boundary has not moved
     leaves the already-armed timer exactly where it is. The panel-drive
     widget is re-evaluated alongside them: it samples on its own timer while
     a bar carries the module and stops — timer and sparkline history — when
     none does. */
  armClockTick();
  armWeatherRefresh();
  if (typeof syncPanelWidget === 'function') syncPanelWidget();
}

/* Feedback for hardware keys. It belongs to the active output rather than the
 * bar, so hidden and fullscreen bars still leave controls visible. One timer is
 * deliberately shared: repeated key presses update the same panel and re-arm
 * its deadline instead of stacking notices. */
function showStatusOsd(status) {
  const kind = status.osd;
  if (!['volume', 'microphone', 'brightness'].includes(kind)) return;
  const value = kind === 'brightness' ? status.brightness
    : kind === 'microphone' ? status.mic_volume : status.volume;
  if (!Number.isFinite(value) || value < 0) return;

  const name = activeOutputName();
  const output = outputs.get(name);
  const el = output?.statusOsdEl;
  if (!el) return;

  if (statusOsdOutput && statusOsdOutput !== name) {
    const old = outputs.get(statusOsdOutput)?.statusOsdEl;
    if (old) old.hidden = true;
    setOverlay(`osd:${statusOsdOutput}`, null);
  }
  statusOsdOutput = name;

  const percent = Math.round(Math.max(0, Math.min(1, value)) * 100);
  const muted = kind === 'volume' ? status.muted === true
    : kind === 'microphone' ? status.mic_muted === true : false;
  const label = kind === 'brightness' ? 'Brightness'
    : kind === 'microphone' ? 'Microphone' : 'Volume';
  const icon = kind === 'brightness' ? '󰃟'
    : kind === 'microphone' ? (muted ? '󰍭' : '󰍬')
      : (muted ? '󰝟' : '󰕾');
  /* Expose the live region before changing its accessible text, so the first
     update is announced as reliably as subsequent updates. */
  el.hidden = false;
  el.querySelector('.status-osd-icon').textContent = icon;
  el.querySelector('.status-osd-level').style.width = `${muted ? 0 : percent}%`;
  el.querySelector('.status-osd-value').textContent = `${percent}%`;
  el.setAttribute('aria-label', `${label}${muted ? ' muted' : ''}, ${percent} percent`);
  setOverlay(`osd:${name}`, el, { passthrough: true });

  if (statusOsdTimer !== null) clearTimeout(statusOsdTimer);
  statusOsdTimer = setTimeout(() => {
    el.hidden = true;
    setOverlay(`osd:${name}`, null);
    statusOsdTimer = null;
    statusOsdOutput = null;
  }, 1200);
}

/* ------------------------------------------------------------------------
 * More to show than fits
 *
 * A bar with more workspaces or windows on it than it has room for used to
 * simply run off the end of the strip: the last buttons were laid out past the
 * edge and painted over the modules on the right, or clipped away with nothing
 * to say anything was missing. What happens instead is one rule, and it is the
 * same for both halves of the chrome — the strip draws a window of its items
 * and exactly one carrier stands for the rest, so a bar that cannot show
 * everything says how much it is not showing.
 *
 * The cost of one button is estimated from the text it is about to carry
 * rather than measured. Measuring is getBoundingClientRect per button, which is
 * a synchronous reflow, and the chrome is re-synced from a relayout — which a
 * divider drag runs once per mousemove. What the estimate is made of is what
 * shell.css already says about the bar: around 7px a glyph, the button's own
 * padding, a 4px gap between buttons, and 16rem — the taskbar's `max-width` —
 * as the ceiling for one entry. It is a budget, not a layout: it decides only
 * whether there is more to say than room to say it, and by how much.
 * --------------------------------------------------------------------- */

const BAR_GLYPH_PX = 7;
const BAR_ITEM_PAD_PX = 22;
const BAR_ITEM_GAP_PX = 4;
/* `.taskbar button { max-width: 16rem }` — and, since the pill cap, every
 * `.workspaces button` too — at the 16px root the bar is set in. */
const BAR_ITEM_MAX_PX = 16 * 16;
/* How much of the output the left half of the bar — workspaces and taskbar —
 * may claim at all. The modules on the right have widths of their own and
 * nothing here can shrink them, so the chrome is the half that yields. */
const BAR_CHROME_SHARE = 0.6;
/* And how much of that the workspace pills may claim before the taskbar gets
 * any: the pills are one digit each on a default desktop, so a strip that
 * eats the whole left half would be a bar showing thirty workspace numbers and
 * no window titles. */
const BAR_WORKSPACE_SHARE = 0.5;

function barItemWidth(item) {
  const text = typeof item?.text === 'string' ? item.text : '';
  return Math.min(BAR_ITEM_MAX_PX, text.length * BAR_GLYPH_PX + BAR_ITEM_PAD_PX);
}

function barItemsWidth(items) {
  if (!Array.isArray(items) || items.length === 0) return 0;
  return items.reduce((sum, item) => sum + barItemWidth(item), 0)
    + BAR_ITEM_GAP_PX * (items.length - 1);
}

/* The width one output's chrome is allowed to claim, or Infinity when the
 * output has not been measured yet — an unbounded bar draws everything, which
 * is the old behaviour and the right answer before there is a screen. */
function barChromeBudget(output) {
  const width = output?.rect?.width;
  if (!Number.isFinite(width) || width <= 0) return Infinity;
  return Math.floor(width * BAR_CHROME_SHARE);
}

/* The items a strip can draw within `budget` pixels.
 *
 * Every item fits: the list comes back untouched. Otherwise a contiguous
 * window of it does, and one carrier is added whose text is how many items the
 * window leaves out:
 *
 *  - an item marked `keep` is never left out. That is the pill of the
 *    workspace this output is showing and the taskbar entry with the
 *    keyboard, and they are the two things the strip exists to report. At most
 *    one of each is marked, which is why a single item is honoured here rather
 *    than a set of them;
 *  - the window is contiguous, so the order of what is drawn is the list's own
 *    order and a strip never looks shuffled;
 *  - when the window starts at the first item the carrier sits after it, which
 *    is the ordinary case: a strip that is too long loses its tail;
 *  - when the window had to be slid along to reach a `keep` item further out,
 *    the carrier sits in front of it instead and one count covers both ends —
 *    only one carrier, always, because a bar with two "+" buttons is a puzzle
 *    rather than a count;
 *  - a single item is never replaced by a carrier. There is nothing hidden, so
 *    there is no count to show, and a lone window's title clipped is worth
 *    more than a "+0".
 *
 * The budget is a soft one in exactly one respect: the item that has to stay
 * visible is drawn even when it alone is wider than the strip. Something over
 * the edge is a bar that looks full; losing the focused window is a bar that
 * lies. */
function fitBarItems(items, budget, noun = 'items') {
  if (!Array.isArray(items) || items.length < 2) return items;
  if (!Number.isFinite(budget)) return items;
  if (barItemsWidth(items) <= budget) return items;

  let last = items.length - 1;
  for (let i = items.length - 1; i >= 0; i--) {
    if (items[i].keep) { last = i; break; }
  }

  /* The carrier's slot is reserved before the window is chosen, and reserved
     at its widest: the count is not known until the window is, and a window
     chosen against a narrower carrier than the one finally drawn could print
     a count that does not fit. */
  const reserve = barItemWidth({ text: `+${items.length}` }) + BAR_ITEM_GAP_PX;

  /* The window grows outward from the item that has to stay: to the right
     first, because a strip that is too long loses its tail — that is the
     ordinary case and the entries nearest the one that matters are the ones
     worth keeping — and then to the left for whatever room is left. */
  let start = last;
  let end = last;
  let used = barItemWidth(items[last]);
  for (let i = last + 1; i < items.length; i++) {
    const width = barItemWidth(items[i]) + BAR_ITEM_GAP_PX;
    if (used + width + reserve > budget) break;
    used += width;
    end = i;
  }
  for (let i = last - 1; i >= 0; i--) {
    const width = barItemWidth(items[i]) + BAR_ITEM_GAP_PX;
    if (used + width + reserve > budget) break;
    used += width;
    start = i;
  }

  const hidden = items.length - (end - start + 1);
  if (hidden <= 0) return items;

  const carrier = {
    key: 'overflow',
    text: `+${hidden}`,
    className: 'overflow',
    label: `${hidden} more ${noun}`,
    current: false,
    /* Read back by syncButtons' one click listener: a carrier stands for items
       it cannot name, so there is nothing for a click on it to activate. */
    carrier: true,
  };
  const shown = items.slice(start, end + 1);
  /* Where it sits: after the window when the window is the head of the list —
     the tail is what went — and in front of it when items went off the left
     edge too. One carrier either way, because one count covers both ends. */
  return start === 0 ? [...shown, carrier] : [carrier, ...shown];
}

/* A row of buttons, kept and updated rather than rebuilt.
 *
 * This used to be replaceChildren() and a fresh element per entry, which cost
 * an allocation and a rebound listener per workspace and per window on every
 * relayout — a divider drag runs one of those per mousemove. It also made the
 * bar unanimatable, which is the reason this changed: a CSS transition needs a
 * previous computed style to move from, and an element created this frame has
 * none. The pill under the active workspace could only ever jump. Keeping the
 * element is what lets shell.css carry the colour across.
 *
 * Reuse is positional, so a listener cannot close over which workspace or
 * window it was made for. It reads that back off the element instead, which is
 * also what makes one listener per button enough for the life of the bar. */
function syncButtons(container, items, activate) {
  const existing = [...container.children];

  for (let i = 0; i < items.length; i++) {
    let button = existing[i];
    if (button === undefined) {
      button = document.createElement('button');
      /* One listener for the life of the element, so it cannot close over the
         item it was made for — it reads the key off the element instead. A
         carrier (see fitBarItems) has no item behind its key: it stands for
         what is hidden, and there is nothing there to activate. */
      button.addEventListener('click', () => {
        if (button._carrier) return;
        activate(button.dataset.key);
      });
      container.append(button);
    }
    const item = items[i];
    /* Not guarded, unlike everything below: a plain property write dirties no
       element, and this one has to change with the position — the last slot
       before a strip shrinks is the carrier's and becomes a real item's. */
    button._carrier = item.carrier === true;
    /* Guarded exactly as renderBarModules() guards its strings: an assignment
       dirties the element whether or not the value is new, and a dirty element
       is a repaint of a bar that mostly has nothing to say. */
    if (button.dataset.key !== item.key) button.dataset.key = item.key;
    if (button.textContent !== item.text) button.textContent = item.text;
    if (button.className !== item.className) button.className = item.className;
    /* Named and stated for a reader, guarded the same way. A workspace button
       is the digit and nothing else — "3" read aloud says nothing about what
       it is or whether you are on it — and the taskbar's `focused` class is
       the only thing that says which window has the keyboard. */
    if (item.label && button.getAttribute?.('aria-label') !== item.label) {
      button.setAttribute?.('aria-label', item.label);
    }
    /* The tooltip, for the same reason the tabs carry one (tiling.js): the
       taskbar ellipsises (`.taskbar button` in shell.css, capped at 16rem),
       so a long title's tail is reachable only by hover — `aria-label` alone
       is invisible to a pointer. `label` is the full text for every item
       here: the workspace pill's is the workspace name, a taskbar entry's
       the window title (with ", floating" appended for a floating window —
       the tooltip saying so is correct). The carrier's label says how much
       is hidden, which is what its tooltip should say too. */
    if (item.label && button.title !== item.label) button.title = item.label;
    if (item.current !== undefined) {
      const current = item.current ? 'true' : 'false';
      if (button.getAttribute?.('aria-current') !== current) {
        button.setAttribute?.('aria-current', current);
      }
    }
  }

  /* Whatever the last render needed and this one does not. */
  for (let i = items.length; i < existing.length; i++) existing[i].remove();
}

function renderBarChrome(name) {
  const output = outputs.get(name);
  if (!output) return;

  /* What the left half of this bar has room for, and what the workspace pills
     take of it before the taskbar is given the rest. Both strips are fitted
     before either is drawn, so the taskbar's budget is the room the pills
     actually used — including the carrier, if they had to clip. See
     fitBarItems. */
  const chrome = barChromeBudget(output);

  /* Built by joining an array rather than by concatenating, so the string is
     the same one every render for an unchanged button and the guard above can
     see that it is. */
  const pills = fitBarItems(sortedWorkspaceIds().map((n) => {
    const host = hostOfWorkspace(n);
    const classes = [];
    if (n === output.workspace) classes.push('active');
    if (host !== null && host !== name) classes.push('elsewhere');
    return {
      key: String(n), text: workspaceCatalog.get(n) ?? String(n),
      className: classes.join(' '),
      label: `Workspace ${workspaceCatalog.get(n) ?? n}`,
      current: n === output.workspace,
      /* The workspace on screen is the one thing this strip is for; it is
         drawn even when the strip has to clip its neighbours. */
      keep: n === output.workspace,
    };
  }), chrome * BAR_WORKSPACE_SHARE, 'workspaces');

  syncButtons(output.workspacesEl, pills,
    (key) => switchWorkspace(name, Number(key)));

  syncButtons(output.taskbarEl,
    fitBarItems(idsOf(output.workspace).filter((id) => views.has(id)).map((id) => {
      const view = views.get(id);
      const classes = [];
      if (id === focusedId) classes.push('focused');
      if (isFloating(id)) classes.push('floating');
      if (isMinimized(id)) classes.push('minimized');
      const text = view.title || view.app_id || `view ${id}`;
      return {
        key: String(id),
        text,
        className: classes.join(' '),
        label: isFloating(id) ? `${text}, floating` : text,
        current: id === focusedId,
        /* The window with the keyboard, for the same reason as the pill: a
           taskbar that clipped it away would stop saying which window has it. */
        keep: id === focusedId,
      };
    }), Math.max(0, chrome - barItemsWidth(pills)), 'windows'),
    (key) => {
      const id = Number(key);
      if (isMinimized(id)) setMinimized(id, false);
      send({ type: 'view.focus', id });
    });

  syncBarRight(output);
}

/* Every write here is guarded, exactly as renderClocks() guards the clock: an
 * assignment to textContent dirties the element whether or not the string is
 * new, and a dirty element is a repaint. A bar nobody can see is skipped
 * outright — it will be redrawn by the relayout that reveals it. */
function renderBarModules(name) {
  const output = outputs.get(name);
  if (!output) return;
  if (output.el.classList.contains('bar-hidden')) return;

  /* Show the active binding mode, as sway's bar does — without it there is no
   * way to tell that hjkl has stopped moving focus and started resizing.
   *
   * HDR shares the indicator, because it is invisible otherwise: the picture
   * changes and nothing says why, and a monitor left in HDR by a mis-hit key
   * looks like a broken colour profile rather than a setting. Both can be true
   * at once, so both are shown. A bar_items override may have dropped the mode
   * badge; only draw it if an element is actually standing there. */
  const labels = [];
  if (output.hdr) labels.push('HDR');
  if (currentMode !== 'default') labels.push(currentMode.toUpperCase());

  if (output.modeEl) {
    const modeText = labels.join(' · ');
    if (output.modeEl.textContent !== modeText) {
      output.modeEl.textContent = modeText;
    }
    if (output.modeEl.hidden !== (labels.length === 0)) {
      output.modeEl.hidden = labels.length === 0;
      /* Only on the way in, and only on the edge. This function runs on every
         status sample, and a badge that re-popped each time would be a piece of
         the desktop animating on its own for as long as resize mode was
         held. */
      if (!output.modeEl.hidden) animateModeIn(output.modeEl);
    }
  }

  const s = lastStatus;
  const m = output.modules;
  /* The clock is cached by the boundary it was formatted for, so a status
     sample between ticks does not format it again — and the cache lookup is
     behind `if (m.clock)`, because a `bar_items` override can leave no clock
     standing on this output at all. */
  if (m.clock) setModule(m.clock, clockTextCached());
  setModule(m.cpu, s.cpu >= 0 ? ` ${Math.round(s.cpu)}%` : '');
  setModule(m.memory, s.memory >= 0 ? `󰍛 ${Math.round(s.memory)}%` : '');
  setModule(m.load, s.load !== undefined ? `󰓅 ${s.load.toFixed(2)}` : '');
  /* `-1` is the compositor's "statvfs failed" sentinel; a filesystem with no
     free space reports exactly 0 and must still draw "0B" — that is the one
     reading the module exists for. */
  setModule(m.disk, s.disk_free >= 0 ? `󰋊 ${formatBytes(s.disk_free)}` : '');
  setModule(m.net, s.net_rx !== undefined
    ? `󰇚 ${formatBytes(s.net_rx)}/s 󰕒 ${formatBytes(s.net_tx)}/s` : '');
  /* The throughput stays the number on the bar — it is what a status bar's
     network module has always been — and which network it is goes in the
     tooltip. Two figures and a name would not fit, and the name is the part
     somebody looks up rather than watches. Only once the picker has been
     opened at least once: nothing talks to NetworkManager before that, so
     until then there is nothing truthful to say. */
  setModuleTitle(m.net, networkTitle());
  /* Not a status sample: nothing in `lastStatus` moves when the chord is
     pressed, so the toggle is drawn from its own state. */
  updateDndToggle(m.dnd);
  syncTray(output);
  renderBarWidgets(output);
}

function setModule(el, text) {
  if (el && el.textContent !== text) el.textContent = text;
}

/* Guarded like setModule and for the same reason: an assignment dirties the
 * element whether or not the string is new, and this runs on every status
 * sample. */
function setModuleTitle(el, title) {
  if (el && el.title !== title) el.title = title;
}

/* What the network module's tooltip says. The wired case matters: a desktop on
 * a cable is online with no network joined, and a tooltip that said "not
 * connected" would be wrong in the way that sends somebody looking for a
 * fault. */
function networkTitle() {
  if (!networkState?.available) return 'network';
  /* Sanitized (see state.js): this is the name a tooltip vouches for, and
     a bidi override in it would reorder the trusted name into a spoof. */
  if (networkState.ssid) return `network — ${displaySsid(networkState.ssid)}`;
  if (networkState.wired) return 'network — wired';
  return 'network — not connected';
}

/* ------------------------------------------------------------------------
 * Do not disturb
 * --------------------------------------------------------------------- */

/* The bar's half of the toggle: the glyph, its state and its input. The state
 * itself is notifications.js's (see setNotificationDnd there), because that is
 * the file that knows what a suppressed popup means. This draws it and asks
 * for the change; it never decides one.
 *
 * A button on the bar rather than only the chord, because the chord is the
 * wrong shape for this: `Mod4+Shift+i` is how somebody already at the keyboard
 * goes quiet, and a switch that is on needs to be visible while it is on —
 * otherwise the desktop is silent and there is nothing on screen saying why. */
const DND_OFF_GLYPH = '󰂚';
const DND_ON_GLYPH = '󰂛';

/* Bound once per element. The elements outlive the state — a status sample
 * updates them in place — so a listener rebound per render would be a leak for
 * no gain. */
function wireDndToggle(el) {
  if (!el || el._dndWired) return;
  el._dndWired = true;
  /* The same shape the tray's own buttons use: a click that is this toggle
     stops at it, so the document's close-everything listener does not treat
     the press as a click that missed a picker. Gated on the element's
     current module: the elements are kept by position across a `bar_items`
     change, so an element wired as `dnd` can be standing for `net` or
     `clock` by the next click — and its module handler (wireWidget, bound
     once like this one) reads `el._module` back at click time for exactly
     that reason. Without the gate, such a reused element toggled DND on
     every click beside its new action. The shipped `<button>` has no
     `_module` — it is never reused — so it is asked whether it is the
     toggle instead: the class the markup gives it. */
  el.addEventListener('click', (e) => {
    if (el._module !== undefined ? el._module !== 'dnd'
      : !el.classList.contains('dnd')) return;
    e.stopPropagation?.();
    toggleNotificationDnd();
  });
  /* A `bar_items` override builds a plain span where the shipped markup has
     a button, and `updateDndToggle` gives it `role="button"` and
     `tabindex="0"` — so it is announced as a button and can take the
     keyboard, but a span has no native activation and Enter/Space would do
     nothing. Answer them here, the way a button does (the keys `keyNavKey`
     activates on): toggle, and stop the press doing anything else — Space
     would otherwise scroll. A real `<button>` already activates on these
     keys and fires the click above, so wiring them there too would toggle
     twice, once on the press and once on the click. A held key repeats;
     one press is one toggle. Gated on the element's current module for the
     click handler's reason: an element reused away from `dnd` must not
     toggle on its new module's keys either. */
  if (String(el.tagName ?? '').toLowerCase() !== 'button') {
    el.addEventListener('keydown', (e) => {
      if (el._module !== 'dnd') return;
      if (e.key !== 'Enter' && e.key !== ' ') return;
      if (isRepeatKeydown(e)) return;
      e.preventDefault?.();
      toggleNotificationDnd();
    });
  }
}

/* Guarded like every other write in this file: this runs on every status
 * sample, and assigning a glyph the element already has is a repaint of the
 * whole desktop. `aria-pressed` and the label change with it, so the state is
 * readable without seeing the colour or the glyph. */
function updateDndToggle(el) {
  if (!el) return;
  const on = notificationDndManual;
  const glyph = on ? DND_ON_GLYPH : DND_OFF_GLYPH;
  if (el.textContent !== glyph) el.textContent = glyph;
  if (el.classList.contains('active') !== on) el.classList.toggle('active', on);
  /* A `bar_items` override builds a plain span where the shipped markup has a
     button; the attributes make the two the same thing to a reader. */
  if (el.getAttribute?.('role') !== 'button') el.setAttribute?.('role', 'button');
  if (el.getAttribute?.('tabindex') !== '0') el.setAttribute?.('tabindex', '0');
  const pressed = on ? 'true' : 'false';
  if (el.getAttribute?.('aria-pressed') !== pressed) {
    el.setAttribute?.('aria-pressed', pressed);
  }
  const label = on ? 'Do not disturb, on' : 'Do not disturb, off';
  if (el.getAttribute?.('aria-label') !== label) {
    el.setAttribute?.('aria-label', label);
  }
  if (el.title !== label) el.title = label;
}

/* Every bar that is showing one. Called when the state changes and from the
 * module pass, so a bar revealed after a change (its modules are skipped while
 * hidden) still draws the state it is in. */
function renderDndToggles() {
  for (const output of outputs.values()) updateDndToggle(output.modules?.dnd);
}

/* ------------------------------------------------------------------------
 * The system tray
 * --------------------------------------------------------------------- */

/* What this bar is willing to put in an `<img>` `src`, or null for "no image".
 *
 * Tray icons, menu-row icons and MPRIS cover art all originate with arbitrary
 * session-bus applications, and the page must never fetch whatever string one
 * of them names. What arrives is already narrow — the compositor resolves tray
 * icons against the icon theme or encodes the item's own pixmap into a
 * `data:` URL (tray.rs icon_by_name / pixmap_url), menu rows the same way,
 * and cover art is `data:` for a local file or the player's own `https://`
 * URL with every other scheme dropped (mpris.rs art_url refuses `file://`
 * precisely so art cannot be a window onto the filesystem) — but that is a
 * contract kept on the far side of an IPC channel. This is the page's half of
 * it: a scheme outside `data:` and `https:` is treated as no icon at all, so
 * a backend that ever passed a raw app-supplied URL through could not make
 * the shell page issue requests on an application's behalf. Mirrors the
 * scheme check the wallpaper path does in commands.js (wallpaperVideoUrl). */
function safeImageUrl(value) {
  if (typeof value !== 'string') return null;
  const url = value.trim();
  return /^data:/i.test(url) || /^https:\/\//i.test(url) ? url : null;
}

/* The tray, replaced whole whenever the compositor sends one.
 *
 * The compositor holds the StatusNotifierWatcher name and does every D-Bus
 * call an item answers; what arrives here is a picture, a label and a key to
 * send back. Nothing in this file knows an item's bus name, and that is the
 * point — the shell cannot address an application, only name which icon was
 * clicked. */
function applyTray(items) {
  /* Whether the menu's own item is gone is answered against the snapshot
     being landed, so it can be decided before the bar is redrawn. */
  const ownItemVanished = trayMenuOpen !== null
    && !(Array.isArray(items) ? items : []).some((item) => item?.id === trayMenuOpen);
  trayItems = Array.isArray(items) ? items : [];
  for (const [, output] of outputs) syncTray(output);
  /* Only the menu's own item going away closes it. An unrelated blink, a
     status flip elsewhere on the bar, used to dismiss the menu mid-
     navigation because every `tray.update` closed it whatever it carried;
     the menu on screen belongs to one item, and only that item leaving the
     snapshot says it is no longer the menu the application published. */
  if (ownItemVanished) closeTrayMenu();
}

/* Where the tray sits on one output's bar, whichever shape built the bar. The
 * override path puts the element in `modules`, the shipped markup has it in
 * the document; both are the same element to this. */
function trayElement(output) {
  return output.modules?.tray ?? output.barEl?.querySelector('.tray') ?? null;
}

/* Kept and updated by position, like the workspace buttons and for the same
 * reason: a status sample arrives and rebuilding the tray on each one would
 * be an allocation and a rebound listener per icon, on a bar
 * that mostly has nothing new to say. The listeners are bound once and read
 * the item back off the element, so they survive an icon changing places. */
function syncTray(output) {
  const container = trayElement(output);
  if (!container) return;

  const existing = [...container.children];
  for (let i = 0; i < trayItems.length; i++) {
    let el = existing[i];
    if (el === undefined) {
      el = document.createElement('button');
      el.className = 'tray-item';
      wireTrayItem(el);
      container.append(el);
    }
    const item = trayItems[i];
    el._tray = item;

    /* The image element exists only while there is an icon to put in it. An
       <img> with no source is a broken image in some engines and a request for
       the page's own URL in others, and neither is a thing to leave on the
       bar. A string that is not a scheme this page fetches is no icon, and
       falls through to the letter below. */
    const icon = safeImageUrl(item.icon);
    if (icon) {
      let img = el._img;
      if (img === undefined) {
        img = el._img = document.createElement('img');
        el.append(img);
      }
      /* Guarded like every other write in this file: assigning a src the
         element already has is a fetch, a decode and a repaint of the whole
         desktop. */
      if (img.src !== icon) img.src = icon;
    } else if (el._img) {
      el._img.remove();
      el._img = undefined;
    }
    /* An item with no icon draws its own first letter, so a program that
       publishes nothing this shell can show is still something to click. */
    const fallback = icon ? '' : (item.title || '?').slice(0, 1).toUpperCase();
    if (el.dataset.fallback !== fallback) el.dataset.fallback = fallback;

    const title = item.tooltip || item.title || '';
    if (el.title !== title) el.title = title;
    const className = `tray-item ${item.status || 'active'}`;
    if (el.className !== className) el.className = className;
  }

  for (let i = trayItems.length; i < existing.length; i++) existing[i].remove();
}

/* ------------------------------------------------------------------------
 * A tray item's menu
 * --------------------------------------------------------------------- */

/* The menu the compositor fetched, drawn where the icon is.
 *
 * Every row here came from the application, through `com.canonical.dbusmenu`
 * and the compositor: the shell decides none of it and invents nothing. What
 * it does decide is the shape — submenus open in place rather than flying out
 * beside the menu, because everything the shell draws over a window is one
 * rectangle it has to name to the compositor, and a submenu hanging outside
 * that rectangle would be drawn behind the window it is meant to be over. An
 * accordion has one rectangle by construction.
 */
let trayMenuCoords = null;

/* The tray icon the open menu belongs to, and what had the keyboard before it
 * took it. Both are for giving the keyboard back where the menu found it —
 * see closeTrayMenu. Null while no menu is open. */
let trayMenuOwner = null;
let trayMenuFocusReturn = null;

/* Where the tray icon standing for one item id is, or null when the item is
 * not on any bar — an application that exited with its own menu open. The
 * menu is opened by a message naming the item, so the icon it belongs to is
 * found by that id rather than remembered from the click: an item can change
 * places on the bar between the click and the menu arriving. */
function trayItemElement(id) {
  for (const [, output] of outputs) {
    const container = trayElement(output);
    if (!container) continue;
    for (const el of container.children) {
      if (el._tray?.id === id) return el;
    }
  }
  return null;
}

function positionTrayMenuAt(x, y, bounds) {
  const width = 240;
  const left = snapI32(Math.max(bounds.left, Math.min(x, bounds.right - width))) ?? 0;
  const top = snapI32(y) ?? 0;
  const maxHeight = Math.max(120, Math.round(bounds.bottom - top - 8));
  trayMenuEl.style.left = `${left}px`;
  trayMenuEl.style.top = `${top}px`;
  trayMenuEl.style.width = `${width}px`;
  trayMenuEl.style.maxHeight = `${maxHeight}px`;
}

function showTrayMenu(message) {
  if (!message || !Number.isFinite(message.x) || !Number.isFinite(message.y)
      || outputs.size === 0) {
    return;
  }
  const reopening = trayMenuOpen === message.id;
  if (!reopening) {
    /* Before keyNavOpen, which is what sends the focus request: what had the
       keyboard when the menu arrived is what gets it back when the menu goes.
       A menu redrawn in place — a submenu answered with more rows — keeps
       both, or the redraw would forget the icon it belongs to. */
    trayMenuOwner = trayItemElement(message.id);
    trayMenuFocusReturn = focusedId;
  }
  trayMenuOpen = message.id;
  trayMenuCoords = { x: message.x, y: message.y };
  trayMenuEl.replaceChildren();
  trayMenuEl.hidden = false;

  const list = document.createElement('div');
  list.className = 'tray-menu-list';
  list.setAttribute('role', 'menu');
  buildTrayMenuRows(list, message.items ?? [], 0);
  trayMenuEl.append(list);
  trayMenuEl.setAttribute('role', 'dialog');
  trayMenuEl.setAttribute('aria-label', 'Tray menu');

  /* Under the icon that was clicked, and inside the screen: a menu opened by
     the rightmost icon on the bar would otherwise run off the edge, and the
     compositor draws exactly the rectangle it is given — including the part
     that is not on any monitor. */
  const bounds = outputBoundsAt(message.x, message.y);
  positionTrayMenuAt(message.x, message.y, bounds);

  /* The keyboard, and the arrows to steer with it. A menu is the one surface
     here that is nothing but rows, and it was the one with no way to choose
     one without a pointer: it is opened by a click on a tray icon, which was
     taken to mean whoever opened it has a pointer to finish it with. That is
     only true of the person who opened it that way. `reopening` is a menu
     redrawn in place — a submenu the application answered with more rows —
     and it must not reset the keyboard to the top of a list somebody has
     already steered down. */
  if (!reopening) keyNavOpen('tray-menu');
  bindKeyNav('tray-menu', trayMenuEl,
    { dismiss: () => closeTrayMenu(true, true) });
  /* After the keys, so the highlight has already moved when this reads it. */
  bindTrayMenuKeys();

  setOverlay('tray-menu', trayMenuEl);
}

/* The keyboard moves this menu, but the application owns it: dbusmenu gives
 * the host the job of saying which row was hovered, which submenu opened and
 * which rows are still open underneath when the menu goes. keys.js already
 * steers, so this only reports where it went — the highlight stays the
 * shell's, and is not sent back for redrawing.
 *
 * Left and Right are the other half, for the submenus the accordion draws.
 * Enter on a row with children already opens and closes it — that is what a
 * click on that row does, and the keyboard goes through the same handler —
 * but it leaves the keyboard on the parent, which is the wrong place to be
 * when the submenu is what is being read. Right opens the submenu under the
 * keyboard and steps into it; Left closes the submenu the keyboard is inside
 * and steps back out onto the row that owns it. Left on the first level is a
 * no-op, because taking the whole menu down is Escape's job and a surface
 * that also closed on Left could not hold a horizontal control. The rows are
 * the ones keys.js walks, so a closed submenu's rows are skipped exactly as
 * they are for the up and down keys.
 *
 * Bound after `bindKeyNav` and re-bound on every open, for the same reason
 * that file gives: `#tray-menu` outlives every menu, so a listener left on it
 * would see the next menu's keys too, and one registered before keys.js would
 * read the highlight before the arrow moved it. */
let trayMenuKeyHandler = null;
function bindTrayMenuKeys() {
  if (trayMenuKeyHandler) {
    trayMenuEl.removeEventListener?.('keydown', trayMenuKeyHandler);
  }
  trayMenuKeyHandler = (e) => {
    if (trayMenuOpen === null) return;
    if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
      const row = keyNavRow('tray-menu');
      if (!row) return;

      if (e.key === 'ArrowRight') {
        if (!row.classList.contains('parent')) return;
        /* The same click the pointer would deliver, so the accordion opens by
           exactly one path — and the row's click handler reports the open to
           the application, by the id it gave the row, the way it reports a
           pointer's. */
        if (!row.classList.contains('open')) row.click();
        const rows = keyNavRows(trayMenuEl);
        const at = rows.indexOf(row);
        const next = rows[at + 1];
        /* Its own first child, not merely whatever row is next: a parent whose
           children are all disabled has nothing to step into, and the row after
           it is a sibling. */
        if (next && next._parentRow === row) {
          keyNavSelect('tray-menu', at + 1);
        }
      } else {
        const parent = row._parentRow ?? null;
        if (parent === null) {
          /* Top level: closing an open submenu from its own row, or standing
             on the first level and leaving the menu alone. */
          if (row.classList.contains('open')) {
            row.click();
            e.preventDefault?.();
          }
          return;
        }
        if (parent.classList.contains('open')) parent.click();
        const rows = keyNavRows(trayMenuEl);
        const at = rows.indexOf(parent);
        if (at >= 0) keyNavSelect('tray-menu', at);
      }
      e.preventDefault?.();
      return;
    }
    const key = e.key === 'ArrowDown' ? 'down' : e.key === 'ArrowUp' ? 'up' : null;
    if (key === null) return;
    const row = keyNavRows(trayMenuEl)[keyNavIndex('tray-menu')];
    if (row?._itemId === undefined) return;
    send({ type: 'tray.menu.key', id: trayMenuOpen, key, item: row._itemId });
  };
  trayMenuEl.addEventListener('keydown', trayMenuKeyHandler);
}

/* The output the click landed on, in layout coordinates, so a menu can be
 * kept on the monitor it was opened from. Falls back to the whole page, which
 * is what a click at a position no output claims would have got anyway. */
function liveOutputBoundsAt(x, y) {
  for (const [, output] of outputs) {
    const rect = output.el?.getBoundingClientRect?.();
    if (!rect || !Number.isFinite(rect.left) || !Number.isFinite(rect.top)
        || !Number.isFinite(rect.width) || !Number.isFinite(rect.height)) {
      continue;
    }
    const right = rect.left + rect.width;
    const bottom = rect.top + rect.height;
    if (x >= rect.left && x < right && y >= rect.top && y < bottom) {
      return { left: rect.left, top: rect.top, right, bottom };
    }
  }
  return null;
}

function outputBoundsAt(x, y) {
  return liveOutputBoundsAt(x, y) ?? { left: 0, top: 0, right: 1e6, bottom: 1e6 };
}

function redockTrayMenu() {
  if (trayMenuOpen === null || trayMenuEl.hidden || !trayMenuCoords) return;
  const bounds = liveOutputBoundsAt(trayMenuCoords.x, trayMenuCoords.y);
  if (!bounds) {
    closeTrayMenu();
    return;
  }
  positionTrayMenuAt(trayMenuCoords.x, trayMenuCoords.y, bounds);
  setOverlay('tray-menu', trayMenuEl);
}

/* One level of rows, and everything under it, indented.
 *
 * A row that has children is a toggle rather than a command: dbusmenu says so
 * by giving it children, and clicking one sends nothing to the application. */
function buildTrayMenuRows(list, items, depth) {
  for (const item of items) {
    if (item.kind === 'separator') {
      const line = document.createElement('div');
      line.className = 'tray-menu-separator';
      list.append(line);
      continue;
    }

    const row = document.createElement('button');
    row.className = 'tray-menu-row';
    /* The application's own id, so what the keyboard reports about a row —
       hovered, opened, chosen — can name it rather than a position. */
    row._itemId = item.id;
    keyNavRowEl(row, item.label);
    /* A menu's rows are menu items, not list options — the difference matters
       to a reader, which announces "menu item 3 of 9" for one and "option" for
       the other. keyNavRowEl sets the list-shaped role every other surface
       here wants; this is the one that wants the other. */
    row.setAttribute('role', item.toggle === 'radio' ? 'menuitemradio'
      : item.toggle ? 'menuitemcheckbox' : 'menuitem');
    if (item.toggle) row.setAttribute('aria-checked', item.checked ? 'true' : 'false');
    if (item.children?.length) row.setAttribute('aria-haspopup', 'true');
    if (!item.enabled) row.classList.add('disabled');
    if (!item.enabled) row.setAttribute('aria-disabled', 'true');
    if (item.checked) row.classList.add('checked');
    if (item.children?.length) row.classList.add('parent');
    if (depth > 0) row.style.paddingLeft = `${8 + depth * 14}px`;

    /* The icon is fetched through the same allowlist the tray's own icons
       are: see safeImageUrl. */
    const icon = safeImageUrl(item.icon);
    if (icon) {
      const img = document.createElement('img');
      img.src = icon;
      row.append(img);
    }

    const label = document.createElement('span');
    label.className = 'tray-menu-label';
    /* A ticked row says so with a mark rather than with colour alone, which
       is the one part of a menu a stylesheet cannot supply: the state is the
       application's and has to be visible without one. */
    const mark = item.toggle === 'radio' ? '◉' : '✓';
    label.textContent = item.checked ? `${mark} ${item.label}` : item.label;
    row.append(label);

    if (item.children?.length) {
      const chevron = document.createElement('span');
      chevron.className = 'tray-menu-chevron';
      chevron.textContent = '▸';
      row.append(chevron);
    }

    /* The pointer landing on a row is what `hovered` answers for, and the
       compositor only ever heard about the keyboard's moves. Rows are
       reported as they are entered — the compositor deduplicates against
       the highlight it already holds, so a row the keyboard is already on
       is not said twice — and a disabled row is a dead end the pointer can
       rest on without the application being told anything it could act on. */
    if (item.enabled) {
      row.addEventListener('mouseenter', () => {
        if (trayMenuOpen === null) return;
        send({ type: 'tray.menu.key', id: trayMenuOpen, key: 'hover', item: item.id });
      });
    }

    row.addEventListener('click', (e) => {
      /* The document closes the menu on any click that is not in it; this is
         in it. */
      e.stopPropagation?.();
      if (!item.enabled) return;
      if (item.children?.length) {
        /* Open in place. The rectangle the compositor was given grows with
           the menu, so it is re-reported after the rows appear. The
           application is told the same thing the keyboard would have told it
           — a submenu opened or closed on this row — so a menu driven by the
           pointer and one driven by the arrow keys reach it alike. */
        const open = row.classList.contains('open');
        row.classList.toggle('open', !open);
        for (const child of [...list.children]) {
          if (child._parentRow === row) child.hidden = open;
        }
        row.setAttribute('aria-expanded', open ? 'false' : 'true');
        send({
          type: 'tray.menu.key',
          id: trayMenuOpen,
          key: open ? 'left' : 'right',
          item: item.id,
        });
        /* The rows the keyboard can stop at just changed — a run of them
           appeared or went — so the highlight is clamped back onto the list
           that now exists. */
        keyNavRefresh('tray-menu');
        setOverlay('tray-menu', trayMenuEl);
        return;
      }
      send({ type: 'tray.menu.click', id: trayMenuOpen, item: item.id });
      /* Chosen, so no `tray.menu.closed` from here: the compositor answers
         this click by telling the application both that the row was clicked
         and that the root menu closed. `notify` off is what leaves that to it;
         `release` still hands the keyboard back from a menu that is going. */
      closeTrayMenu(false, true);
    });
    list.append(row);

    if (item.children?.length) {
      const before = list.children.length;
      buildTrayMenuRows(list, item.children, depth + 1);
      for (let i = before; i < list.children.length; i++) {
        const child = list.children[i];
        /* Which parent a row belongs to, so opening one shows exactly its own
           descendants. Written on the element rather than kept in a map: the
           menu is rebuilt from scratch every time it opens. */
        if (child._parentRow === undefined) child._parentRow = row;
        child.hidden = true;
      }
    }
  }
}

/* Take the menu down. `notify` is false when the application already knows —
 * the compositor answered the `tray.menu.click` that chose a row by telling it
 * the row was clicked and the menu closed.
 *
 * `release` says the menu ended because somebody finished with it rather than
 * because the keyboard went somewhere else. That is the one case where it is
 * this code's job to hand the keyboard on: `keyNavClose` gives it back to the
 * window that had it, when that window is still there, and a menu opened from
 * the bar has no window to go back to — the keyboard is the shell's. So the
 * icon that opened the menu is where the page's focus goes, and the shell asks
 * for the keyboard it is already keeping. Neither is sent when the menu was
 * closed by a window taking focus: that window is where the keyboard belongs,
 * and a menu that pulled it back would make choosing a window a keystroke
 * away from choosing the bar again. */
function closeTrayMenu(notify = true, release = false) {
  if (trayMenuOpen === null) return;
  if (notify) send({ type: 'tray.menu.closed', id: trayMenuOpen });
  trayMenuOpen = null;
  trayMenuCoords = null;
  const owner = trayMenuOwner;
  const restore = trayMenuFocusReturn;
  trayMenuOwner = null;
  trayMenuFocusReturn = null;
  keyNavClose('tray-menu');
  /* Back to the bar: the icon, and the keyboard request that keeps the page
     able to act on the key that lands on it. `keyNavClose` has already given
     the keyboard to the window that had it, where there still is one. */
  const backToBar = release && (restore === null || !views.has(restore));
  trayMenuEl.replaceChildren();
  trayMenuEl.hidden = true;
  setOverlay('tray-menu', null);
  if (backToBar) {
    send({ type: 'shell.focus' });
    owner?.focus?.();
  }
}

/* An item's input, bound once at build.
 *
 * Where the pointer is matters: an application opening its own menu is handed
 * a position and puts its window there, so what is sent is the bottom left of
 * the icon — the menu then hangs off the icon rather than off the pointer,
 * which is where every other tray puts it. The coordinates are page
 * coordinates, and the page spans the whole output layout, so they are already
 * what the compositor means by a position. */
function wireTrayItem(el) {
  const at = (button) => {
    const item = el._tray;
    if (!item) return;
    const rect = el.getBoundingClientRect();
    const x = snapI32(rect?.left);
    const y = snapI32((rect?.top ?? NaN) + (rect?.height ?? NaN));
    if (x === null || y === null) return;
    send({
      type: 'tray.activate',
      id: item.id,
      button,
      x,
      /* The bottom edge, added rather than read: `bottom` is a live rect's
         own field and every measurement in this shell goes through top and
         height, which is what the geometry the compositor is sent is made
         of. */
      y,
    });
  };

  /* Left click activates — which for an item that says it is a menu opens the
     menu instead, decided by the compositor because the property is the
     item's own. */
  el.addEventListener('click', () => at('primary'));
  /* Right click is the menu, as it is everywhere else on a desktop. The
     engine's own context menu is already suppressed for the shell; this
     preventDefault is for the backends where that is per element. */
  el.addEventListener('contextmenu', (e) => {
    e.preventDefault();
    at('menu');
  });
  /* Middle click is the secondary action. Items that do not implement it
     answer an error the compositor logs and drops. */
  el.addEventListener('auxclick', (e) => {
    if (e.button === 1) at('secondary');
  });
  el.addEventListener('wheel', (e) => {
    const item = el._tray;
    if (!item) return;
    e.preventDefault();
    /* One step per notch, in whichever axis turned. A volume applet is the
       usual consumer and it wants the sign, not the pixel delta. */
    const horizontal = Math.abs(e.deltaX) > Math.abs(e.deltaY);
    send({
      type: 'tray.scroll',
      id: item.id,
      delta: (horizontal ? e.deltaX : e.deltaY) < 0 ? 1 : -1,
      orientation: horizontal ? 'horizontal' : 'vertical',
    });
  });
}

/* ------------------------------------------------------------------------
 * Extra widgets / bar override
 * --------------------------------------------------------------------- */

/* The extra widgets a config file asked for, beyond the bar's own modules.
 * Empty is the default bar, exactly as it shipped — nothing here changes what
 * the modules it was born with draw. */
let barWidgets = [];
let barWidgetsSignature = '[]';

/* A full override of the right side of the bar, as `bar_items`: a bare string
 * names a built-in module (`"net"`, `"clock"`, ...), an object names a widget.
 * Null is the default bar. When set, the shell draws exactly this list, in
 * order, and nothing else — which is how a widget sits anywhere the built-ins
 * can, not just after them. */
let barItems = null;
let barItemsSignature = 'null';

function setBarWidgets(widgets) {
  const next = Array.isArray(widgets) ? widgets.slice() : [];
  const signature = JSON.stringify(next);
  if (signature === barWidgetsSignature) return false;
  barWidgetsSignature = signature;
  barWidgets = next;
  return true;
}

function setBarItems(items) {
  const next = Array.isArray(items) ? items : null;
  const signature = JSON.stringify(next);
  if (signature === barItemsSignature) return false;
  barItemsSignature = signature;
  barItems = next;
  return true;
}

/* Apply both bar lists as one Config carries them. Each list is keyed by its
 * serialised value so an unchanged re-application (the Config reply to
 * `view.query` after every layer-shell announcement) rebuilds nothing, and
 * when one or both did change the bars render once rather than once per list.
 * `force` is for the async extension pass that arrives after a widget script
 * finished loading: the list is unchanged but a newly registered descriptor
 * still has to mount on the next sync. */
function applyBarConfig(widgets, items, { force = false } = {}) {
  const widgetsChanged = setBarWidgets(widgets);
  const itemsChanged = setBarItems(items);
  if (!force && !widgetsChanged && !itemsChanged) return false;
  renderBars();
  refreshWeather();
  return true;
}

/* Called when the compositor sends them with the config. The elements are
 * built on the next chrome render, which every output hits when it is laid
 * out; the weather fetch is kicked off here because it owes nothing to any
 * output. */
function applyBarWidgets(widgets) {
  if (!setBarWidgets(widgets)) return false;
  renderBars();
  refreshWeather();
  return true;
}

/* A full bar override, or the default bar when `items` is absent. Present but
 * empty draws nothing on the right — the user asked for no contents at all. */
function applyBarItems(items) {
  if (!setBarItems(items)) return false;
  renderBars();
  refreshWeather();
  return true;
}

/* A widget definition's options, never null: the contract hands the ctx an
 * object even when the config omitted `options`, and a widget that reached for
 * `ctx.options.foo` should get `undefined` rather than a throw. */
function widgetOptions(options) {
  return options && typeof options === 'object' ? options : {};
}

/* The frozen context a custom widget is handed. One is built per mount and
 * kept on the element (`el._customCtx`) so `update` and `destroy` see the same
 * object `mount` did — including the same `options` snapshot. `tick` is the
 * widget asking for a redraw of the custom widgets now, which is what a widget
 * fed by a fetch or its own timer needs rather than waiting for the next
 * periodic status sample. `el` is the element the widget is drawn into; it
 * is passed for symmetry with mount/update/destroy and is where a widget's own
 * children live. */
function widgetContext(name, options, el) {
  return Object.freeze({
    name,
    options,
    get status() { return lastStatus; },
    send,
    exec: (command) => send({ type: 'shell.exec', command }),
    tick: () => renderBarsWidgets(),
  });
}

/* One custom widget's (name, options) identity on an element. A change in
 * either is a different widget as far as the descriptor is concerned, so it is
 * torn down and mounted again; the serialised options make the key cheap to
 * compare on every render without keeping a deep copy around. */
function customWidgetKey(w) {
  return `custom:${w.name}:${JSON.stringify(w.options ?? null)}`;
}

/* Run one phase of a custom widget's code — mount, update or destroy —
 * containing whatever it throws.
 *
 * A widget extension is user-installed JavaScript running inline in the shell
 * page, and every call into it is on a path the desktop depends on: `mount`
 * runs inside the `config` message that opens the initial-config gate, and an
 * uncaught throw there aborts the message before finishLayoutConfig ever runs,
 * so every later view message queues in pendingViewReplay forever — the
 * desktop comes up with no windows and stays that way, because the next config
 * throws at the same place. `update` runs on every status sample, where a
 * throw would take the rest of the bar's widgets down with it, and `destroy`
 * runs while the bar is being re-synced. The extension's error is logged and
 * its widget left undrawn; an extension must not be able to take the shell
 * down with it. */
function runCustomWidgetPhase(name, descriptor, phase, el, ctx) {
  const fn = descriptor[phase];
  if (typeof fn !== 'function') return;
  try {
    fn.call(descriptor, el, ctx);
  } catch (error) {
    console.error(`custom widget "${name}" ${phase}: ${error?.message ?? error}`);
  }
}

/* Run a mounted custom widget's teardown, if it has one. */
function destroyCustomWidget(el, mounted) {
  runCustomWidgetPhase(mounted.name, mounted.descriptor, 'destroy',
    el, mounted.ctx);
}

/* Take any custom widget off an element and forget it — when its position is
 * reused for a built-in module, or the element is about to leave the bar.
 * Destroy runs first, so a widget that owns timers or listeners can stop them
 * against the same context it was mounted with. */
function clearCustomWidget(el) {
  const mounted = el._custom;
  if (!mounted) return;
  destroyCustomWidget(el, mounted);
  el._custom = undefined;
  el._customCtx = undefined;
  el._customKey = undefined;
  el._customWarned = undefined;
  if (el.dataset.widget?.startsWith('custom:')) delete el.dataset.widget;
}

/* Mount, update, or leave alone the custom widget one element stands for. The
 * descriptor is looked up fresh every sync so an extension script that only
 * registered after the first render — the config was applied immediately, the
 * script was still loading — mounts on the next one; that is why the
 * descriptor identity is part of the remount condition and not just the key.
 * `el._custom` remembers what is mounted so the same (name, options) is never
 * mounted twice. */
function syncCustomWidget(el, w) {
  const descriptor = widgetRegistry.get(w.name) ?? null;
  const key = customWidgetKey(w);
  const mounted = el._custom;
  if (!mounted || mounted.name !== w.name || mounted.descriptor !== descriptor
      || el._customKey !== key) {
    if (mounted) destroyCustomWidget(el, mounted);
    el._custom = undefined;
    el._customCtx = undefined;
    el._customKey = key;
    if (descriptor) {
      const ctx = widgetContext(w.name, widgetOptions(w.options), el);
      el._custom = { name: w.name, descriptor };
      el._customCtx = ctx;
      /* mount once, then update right after, so a widget that draws only in
         `update` still shows something the first time. Both contained: see
         runCustomWidgetPhase for why an extension throw is never fatal. */
      runCustomWidgetPhase(w.name, descriptor, 'mount', el, ctx);
      runCustomWidgetPhase(w.name, descriptor, 'update', el, ctx);
    }
  }
  /* A widget with no script yet leaves its element empty and says so once per
   * (name, options) rather than on every relayout that re-syncs it. */
  if (!descriptor) {
    if (el._customWarned !== key) {
      el._customWarned = key;
      console.error(`custom widget "${w.name}" is not registered`);
    }
  } else if (el._customWarned) {
    el._customWarned = undefined;
  }
  /* The shell owns what every widget element carries — the data attribute and
     the tooltip — so a custom widget never writes them and a built-in landing
     on the same element cannot inherit them. */
  const widget = `custom:${w.name}`;
  if (el.dataset.widget !== widget) el.dataset.widget = widget;
  const title = descriptor ? widgetTitle(w, el._customCtx) : '';
  if (el.title !== title) el.title = title;
}

function widgetTitle(w, ctx) {
  switch (w.type) {
    case 'disk': return `free on ${w.path || '/'}`;
    case 'weather': return `weather for ${(w.location || '').trim()}`.trim();
    case 'volume': return 'volume';
    case 'mic': return 'microphone';
    /* The media widget writes its own, from what is playing. */
    case 'mpris': return '';
    case 'battery': return 'battery';
    case 'ai': return `${w.provider || 'AI'} usage`;
    /* A custom widget's tooltip is its own: the descriptor carries a fixed
       string or a function of its context. Anything else leaves the tooltip
       empty rather than letting the string "undefined" reach the bar. */
    case 'custom': {
      const descriptor = widgetRegistry.get(w.name);
      if (!descriptor) return '';
      if (typeof descriptor.title === 'function') {
        const fallback = widgetContext(w.name, widgetOptions(w.options), null);
        const value = descriptor.title(ctx ?? fallback);
        return typeof value === 'string' ? value : '';
      }
      return typeof descriptor.title === 'string' ? descriptor.title : '';
    }
  }
  return '';
}

function moduleTitle(name) {
  switch (name) {
    case 'tray': return '';
    case 'dnd': return 'do not disturb';
    case 'clock': return 'calendar';
    case 'net': return 'network';
    case 'disk': return 'free on /';
    case 'cpu': return 'cpu';
    case 'load': return 'load average';
    case 'memory': return 'memory';
    case 'panel': return 'panel drive';
    default: return '';
  }
}

/* The widget's element-bound input. The bar is the shell page, so a pointer
 * over a widget already reaches the DOM; these listeners turn that into shell
 * commands the compositor runs on the host. Which input means what is per
 * widget kind: a disk opens its mount, a weather opens the place, a volume
 * scrolls in 5% steps and a right click mutes. Each element is wired once,
 * at build — the widget it answers to is read back off the element so the
 * listener survives a positional rebuild, when the config changes which
 * widget sits where. */
function wireWidget(el) {
  /* shQuote is declared in commands.js, which loads after this file. A widget
     only builds a command from its click handler, and every script has loaded
     by the time one can run, so the helper is there when it is called. What it
     quotes is config-supplied text — a path, a location — and must be quoted
     for /bin/sh rather than for JSON: `JSON.stringify` leaves `$`, backticks
     and backslashes alone, and `/bin/sh -c` expands them inside double
     quotes. */
  const cmd = (line) => send({ type: 'shell.exec', command: line });
  /* Audio goes through the compositor rather than through `shell.exec`, and
     the reason is ordering rather than tidiness: a spawned `wpctl` and a
     `status.refresh` in the next message are a race the refresh usually wins,
     so the bar redraws the volume that was already there and the new one waits
     for the next periodic tick. `status.volume` changes and samples in that
     order, so it cannot. */
  const audio = (widget, body) => send({
    type: 'status.volume',
    target: widget.type === 'mic' ? 'source' : 'sink',
    ...body,
  });

  /* The element carries its own widget (`el._widget`), set by the sync pass;
     the handlers below are bound once and read it, so they always act on the
     widget the element currently stands for. */
  el.addEventListener('click', (e) => {
    const w = el._widget;
    if (!w) {
      /* A module rather than a widget. Only one of them answers a click: the
         network module opens the picker, the way the battery widget opens the
         profile list. Stopped here so the document's own listener — which
         closes every picker — does not close the one this just opened. */
      if (el._module === 'net') {
        e.stopPropagation?.();
        toggleNetworkPicker();
      } else if (el._module === 'clock') {
        /* And the clock, which opens the calendar under itself — stopped for
           the same reason: the document's listener closes every dropdown, and
           the click that opened this one would be the click that closed it.
           The element is handed over so the panel hangs off the clock that was
           pressed, which on a two-monitor desk is not the same as the first
           one the shell knows about. */
        e.stopPropagation?.();
        toggleCalendar(el);
      }
      return;
    }
    if (w.type === 'mpris') {
      /* A click that missed the buttons — on the cover or the title — is the
         same as pressing play. */
      send({ type: 'mpris.control', action: 'play-pause' });
    } else if (w.type === 'battery') {
      /* Stopped for the same reason the network module above is: without it
         the document's listener — the one that closes every picker — would
         close the one this click just opened. */
      e.stopPropagation?.();
      togglePowerPicker();
    } else if (w.type === 'ai' && w.provider === 'openai') {
      const auth = aiAuth.get('openai');
      if (auth?.state === 'pending' && auth.url) {
        cmd(`xdg-open ${shQuote(auth.url)}`);
      } else if (!aiUsage.has('openai')) {
        send({ type: 'ai.login', provider: 'openai' });
      }
    } else if (w.type === 'disk') {
      /* Open the mount in the default file manager — for this user that is
         a terminal at the directory. `xdg-open` respects the system default,
         whichever it is. */
      cmd(`xdg-open ${shQuote(w.path || '/')}`);
    } else if (w.type === 'weather') {
      const loc = (w.location || '').trim();
      if (!loc) return;
      /* Open the place in a browser, pointed at where it is. */
      cmd(`xdg-open ${shQuote(`https://www.google.com/maps/search/?api=1&query=${encodeURIComponent(loc)}`)}`);
    }
  });
  el.addEventListener('wheel', (e) => {
    const w = el._widget;
    if (w?.type === 'mpris') {
      e.preventDefault();
      /* Scrolling a media widget skips, which is what every bar that has one
         does: up for the track before, down for the one after. */
      send({ type: 'mpris.control', action: e.deltaY < 0 ? 'previous' : 'next' });
      return;
    }
    if (!w || (w.type !== 'volume' && w.type !== 'mic')) return;
    e.preventDefault();
    /* Scrolling is the natural volume gesture: up to raise, down to lower,
       in 5% steps. `deltaY < 0` is wheel-up on a normal wheel. A mic widget
       drives the microphone rather than the speakers. */
    audio(w, { delta: e.deltaY < 0 ? 5 : -5 });
  });
  el.addEventListener('contextmenu', (e) => {
    const w = el._widget;
    if (!w || (w.type !== 'volume' && w.type !== 'mic')) return;
    e.preventDefault();
    /* Right click toggles mute, matching the audio convention — the speakers
       for a volume widget, the microphone for a mic widget. */
    audio(w, { mute: true });
  });
}

/* The default shape: the shipped modules (from index.html) stay put and the
 * `bar_widgets` additions are appended after them. Widget elements keep and
 * update by position, like the chrome buttons, so a status sample never
 * rebuilds them. */
function syncBarWidgets(output) {
  const container = output.barEl.querySelector('.bar-right');
  const els = output.widgetsEls ?? (output.widgetsEls = []);

  for (let i = 0; i < barWidgets.length; i++) {
    let el = els[i];
    if (el === undefined) {
      el = document.createElement('span');
      el.className = 'module widget';
      wireWidget(el);
      container.append(el);
      els[i] = el;
    }
    const w = barWidgets[i];
    el._widget = w;
    /* A custom widget is a different machine: it mounts, owns its own children
       and is kept by (name, options) rather than by the string key below. An
       element reused from a built-in kind has to have the custom widget taken
       off first. */
    if (w.type === 'custom') {
      syncCustomWidget(el, w);
      continue;
    }
    clearCustomWidget(el);
    const key = `${w.type}:${w.path || w.location || w.provider || ''}`;
    if (el.dataset.widget !== key) el.dataset.widget = key;
    const title = widgetTitle(w);
    if (el.title !== title) el.title = title;
  }
  /* Whatever the last config wanted and this one does not. A custom widget
     gets its destroy before its element leaves the bar. */
  for (let i = barWidgets.length; i < els.length; i++) {
    if (els[i]) {
      clearCustomWidget(els[i]);
      els[i].remove();
    }
    els[i] = undefined;
  }
  output.widgetsEls = els.filter(Boolean);
}

/* The module name a right-side element answers to, or null if it is a widget.
 * Mode is declared a module so the override can place the badge anywhere;
 * the element class keeps the default `mode` (no `module` prefix) so the
 * stylesheet matches it as it always has. */
function rightElementClass(item) {
  if (typeof item === 'string') {
    return item === 'mode' ? 'mode' : `module ${item}`;
  }
  return 'module widget';
}

/* Build the bar's right side, kept and updated positionally like the chrome
 * buttons. Two shapes share this function:
 *
 *  - with `barItems` set, the whole right side is rebuilt from the list —
 *    modules and widgets interleaved in the order the config named them;
 *  - with it absent, the shipped modules (from index.html) stay and the
 *    `bar_widgets` additions are appended after them, as they always were.
 */
function syncBarRight(output) {
  const container = output.barEl.querySelector('.bar-right');

  /* No override: the shipped modules (from index.html) stay put and the
     bar_widgets additions are appended after them. If a previous config did
     override the bar, take those elements off first so the default shape is
     clean. */
  if (barItems === null) {
    if (output.barItemsEls) {
      for (const el of output.barItemsEls) {
        clearCustomWidget(el);
        el.remove();
      }
      output.barItemsEls = undefined;
      /* The widget elements the override built went out with it, so the
         default path builds its own rather than reusing detached ones — and
         its widget defs go with them. */
      output.widgetsEls = undefined;
      output.barItemsWidgets = undefined;
      /* The shipped markup was detached rather than dropped when the first
         override was built (below), so put it back — a querySelector cannot
         find an element that is no longer in the document, and a bar that had
         once been overridden would have kept an empty right side and null
         module refs for the rest of the session. */
      if (output.barDefaultEls) {
        for (const el of output.barDefaultEls) container.append(el);
        output.barDefaultEls = undefined;
      }
      /* The default module refs come back from the markup; see outputs.js. */
      output.modules = {
        tray: container.querySelector('.tray'),
        dnd: container.querySelector('.dnd'),
        clock: container.querySelector('.clock'),
        cpu: container.querySelector('.cpu'),
        memory: container.querySelector('.memory'),
        load: container.querySelector('.load'),
        disk: container.querySelector('.disk'),
        net: container.querySelector('.net'),
      };
      output.modeEl = container.querySelector('.mode');
    }
    syncBarWidgets(output);
    /* The shipped toggle is a button in the markup, so its click is bound
       here rather than by wireWidget — which only ever sees elements this file
       created. Guarded per element inside. */
    wireDndToggle(container.querySelector('.dnd'));
    return;
  }

  /* First time an override is drawn: the shipped modules sit in the markup
     (index.html) and the override replaces all of them, so empty the right
     side before building. Only on the first build — after that the elements
     are ours and kept by position. Check BEFORE binding the fresh array
     below, or the guard would never see it was undefined. */
  const firstBuild = output.barItemsEls === undefined;
  const els = output.barItemsEls ?? (output.barItemsEls = []);
  const widgetDefs = [];

  if (firstBuild) {
    /* Detached, not dropped: the shipped modules are the only copy of the
       default bar this output has, and a config that later drops `bar_items`
       has to be able to put them back. The widgets the default path appended
       are not part of that markup, so they go for good and the override
       builds its own. */
    const widgets = new Set(output.widgetsEls || []);
    const children = [...container.children];
    if (output.barDefaultEls === undefined) {
      output.barDefaultEls = children.filter((el) => !widgets.has(el));
    }
    for (const child of children) {
      clearCustomWidget(child);
      child.remove();
    }
    output.widgetsEls = undefined;
  }

  for (let i = 0; i < barItems.length; i++) {
    let el = els[i];
    if (el === undefined) {
      el = document.createElement('span');
      wireWidget(el);
      container.append(el);
      els[i] = el;
    }
    const item = barItems[i];
    const cls = rightElementClass(item);
    if (el.className !== cls) el.className = cls;

    if (typeof item === 'string') {
      el._widget = null;
      /* Which built-in module this element is standing for, read back by the
         click handler: the elements are kept by position and a config change
         can move a different module onto this one. */
      el._module = item;
      /* An element reused from a custom widget drops it before becoming a
         module. */
      clearCustomWidget(el);
      /* The do-not-disturb override row is the same toggle as the shipped
         one, in a plain span; wireDndToggle is what makes it press. */
      if (item === 'dnd') wireDndToggle(el);
      const title = moduleTitle(item);
      if (el.title !== title) el.title = title;
    } else {
      el._widget = item;
      el._module = null;
      if (item.type === 'custom') {
        syncCustomWidget(el, item);
      } else {
        clearCustomWidget(el);
        const key = `${item.type}:${item.path || item.location || item.provider || ''}`;
        if (el.dataset.widget !== key) el.dataset.widget = key;
        const title = widgetTitle(item);
        if (el.title !== title) el.title = title;
      }
      /* Keep the widget's own definition, in order, so the render pass below
         and the weather fetch can reach it. */
      widgetDefs[widgetDefs.length] = item;
    }
  }

  /* Whatever the previous override asked for and this one does not. A custom
     widget gets its destroy before its element leaves the bar. */
  for (let i = barItems.length; i < els.length; i++) {
    if (els[i]) {
      clearCustomWidget(els[i]);
      els[i].remove();
    }
    els[i] = undefined;
  }
  output.barItemsEls = els.filter(Boolean);

  /* Re-point the module refs the render pass reads, so the built-in modules
     drawn from the override land on their own elements. */
  const modules = {};
  for (let i = 0; i < barItems.length; i++) {
    const item = barItems[i];
    if (typeof item === 'string' && item !== 'mode') modules[item] = els[i];
  }
  output.modules = modules;
  output.modeEl = els[barItems.findIndex((it) => it === 'mode')] ?? null;

  /* Widgets render through the shared widget path regardless of which shape
     built them, but the override's list is kept on the output rather than
     written to the global: `bar_widgets` is a config of its own, applied
     before this one (commands.js), and overwriting it here left a config that
     dropped `bar_items` and added `bar_widgets` drawing the old override's
     widgets instead of the ones it asked for. */
  output.barItemsWidgets = widgetDefs;
  output.widgetsEls = els.filter((_, i) => barItems[i] !== undefined &&
    typeof barItems[i] !== 'string');
}

/* Each widget is a short string drawn from the status sample (disk, volume)
 * or the weather cache. Every write is guarded like the modules above: an
 * assignment to textContent dirties the element whether or not the string is
 * new, and a dirty element is a repaint. */
function renderBarWidgets(output) {
  const s = lastStatus;
  /* An overridden bar draws the widgets its own `bar_items` named; a default
     one draws the shared `bar_widgets`. Either way the list is in the same
     order the elements were built in. */
  const defs = output.barItemsWidgets || barWidgets;
  (output.widgetsEls || []).forEach((el, i) => {
    const w = defs[i];
    if (!w) return;
    /* A custom widget draws its own contents; its only job here is the
       per-tick update, and the assignment below must not run or it would throw
       children the widget built away. */
    if (w.type === 'custom') {
      const mounted = el._custom;
      if (mounted) {
        /* Contained: one throwing widget must not stop the tick from
           updating every widget after it. See runCustomWidgetPhase. */
        runCustomWidgetPhase(mounted.name, mounted.descriptor, 'update',
          el, el._customCtx);
      }
      return;
    }
    let text = '';
    if (w.type === 'disk') {
      const path = w.path || '/';
      const mount = (s.mounts || []).find((m) => m.path === path);
      if (mount && mount.total > 0) text = `󰋊 ${path} ${formatBytes(mount.free)}`;
    } else if (w.type === 'volume' || w.type === 'mic') {
      /* The two audio widgets render the same way — a glyph and a percentage
         — but read different halves of the sample: volume reads the sink,
         mic reads the source. A muted node keeps its percentage (the two are
         independent), only the glyph changes. */
      const isMic = w.type === 'mic';
      const vol = isMic ? s.mic_volume : s.volume;
      const muted = isMic ? s.mic_muted : s.muted;
      if (vol >= 0) {
        const pct = Math.round(vol * 100);
        /* md-microphone/md-microphone_off (U+F036C/U+F036D) and
           md-volume_high/md-volume_off. The mic drew U+F02DB and U+F02DC,
           which are md-hololens and md-home — a headset and a house where a
           microphone belongs. */
        const on = isMic ? '󰍬' : '󰕾';
        const off = isMic ? '󰍭' : '󰝟';
        text = `${muted ? off : on} ${pct}%`;
      }
    } else if (w.type === 'weather') {
      text = weatherText(w.location || '');
    } else if (w.type === 'mpris') {
      /* The one widget that is not a string. It draws buttons, so it owns its
         own children and returns before the assignment below — which would
         throw them all away. */
      syncMprisWidget(el);
      return;
    } else if (w.type === 'battery') {
      text = batteryText();
    } else if (w.type === 'ai') {
      text = aiUsageText(w.provider);
      const title = aiUsageTitle(w.provider);
      if (el.title !== title) el.title = title;
    }
    if (el.textContent !== text) el.textContent = text;
  });
}

function aiUsageText(provider) {
  const usage = aiUsage.get(provider);
  if (!usage) {
    const auth = aiAuth.get(provider);
    if (provider === 'openai' && auth?.state === 'pending') {
      return `OpenAI ${auth.code || 'signing in'}`;
    }
    return provider === 'openai' ? 'OpenAI sign in' : '';
  }
  const name = provider === 'openai' ? 'OpenAI'
    : provider === 'openrouter' ? 'OpenRouter' : 'Claude';
  if (Number.isFinite(usage.remaining)) {
    return `${name} $${usage.remaining.toFixed(2)}`;
  }
  const windows = [];
  if (Number.isFinite(usage.primary)) {
    windows.push(`${aiWindowLabel(usage.primary_seconds)} ${Math.round(usage.primary)}%`);
  }
  if (Number.isFinite(usage.secondary)) {
    windows.push(`${aiWindowLabel(usage.secondary_seconds)} ${Math.round(usage.secondary)}%`);
  }
  return windows.length ? `${name} ${windows.join(' ')}` : '';
}

function aiWindowLabel(seconds) {
  if (!Number.isFinite(seconds)) return 'usage';
  if (seconds % 86400 === 0) return `${seconds / 86400}d`;
  if (seconds % 3600 === 0) return `${seconds / 3600}h`;
  return 'usage';
}

function aiUsageTitle(provider) {
  const usage = aiUsage.get(provider);
  if (!usage) {
    const auth = aiAuth.get(provider);
    if (auth?.state === 'pending') {
      return `Enter ${auth.code} at ${auth.url}`;
    }
    if (auth?.state === 'error') return auth.message || 'OpenAI sign-in failed';
    return provider === 'openai' ? 'Click to sign in with OpenAI'
      : `${provider || 'AI'} usage`;
  }
  if (Number.isFinite(usage.remaining)) return 'OpenRouter credits remaining';
  const reset = (value) => {
    if (!value) return '';
    const date = /^\d+$/.test(String(value))
      ? new Date(Number(value) * 1000) : new Date(value);
    return Number.isNaN(date.getTime()) ? '' : date.toLocaleString();
  };
  return [usage.primary_reset &&
      `${aiWindowLabel(usage.primary_seconds)} resets ${reset(usage.primary_reset)}`,
    usage.secondary_reset &&
      `${aiWindowLabel(usage.secondary_seconds)} resets ${reset(usage.secondary_reset)}`]
    .filter(Boolean).join('\n') || `${provider} usage`;
}

/* Charge and charging state, as UPower last reported them. Empty when there
 * is no battery — a desktop, or a laptop whose DisplayDevice has gone —
 * so the widget collapses through `.module:empty`. */
function batteryText() {
  const bat = powerState?.batteries?.[0];
  if (!bat || !(bat.percentage >= 0)) {
    /* No battery to warn about: forget every threshold, so a battery that
       comes back — a DisplayDevice that went away and returned — starts
       unfired rather than carrying warnings from a previous device. The
       toasts those warnings fired go with them, for the same reason a
       recovery above a threshold takes its own down: a device that is gone
       has no charge left to warn about. */
    lowBatteryWarned.clear();
    for (const t of LOW_BATTERY_THRESHOLDS) dropLowBatteryToast(t.state);
    return '';
  }
  checkLowBattery(bat);
  const pct = Math.round(bat.percentage);
  /* md-battery / md-battery-charging / md-battery-alert. Alert is empty. */
  const glyph = bat.state === 'charging' ? '󰂄'
    : bat.state === 'empty' ? '󰂃'
    : '󰁹';
  return `${glyph} ${pct}%`;
}

/* ------------------------------------------------------------------------
 * Low battery warnings
 *
 * applyPower (power.js) runs this on every power sample, widget or not,
 * which is exactly the tick a warning must not repeat on: UPower sends
 * `power.update` whenever the percentage moves, so a naive "warn at 15%"
 * would toast at 15, 14, 13 … until the machine died. Each threshold fires
 * once per discharge and is re-armed only after the charge has been above
 * it again — the usual plug-in-and-go-past-it journey. 5% is the critical
 * one ("plug in now"); a laptop that starts the shell already below a
 * threshold warns for it once on the first sample, which is the one moment
 * a warning is most likely to be needed rather than noise.
 *
 * The toast is drawn by showNotification() (notifications.js) with a
 * shell-local id, so it inherits that path's suppression for free: manual
 * Do Not Disturb, an active screencast, a fullscreen window over the output
 * it would land on, and a notification extension's filter all keep it off
 * the screen exactly as they keep any other popup off. The threshold is
 * still marked fired before the call, suppression or not — lifting DND
 * must not replay a warning about a charge state that has since moved on,
 * the same rule the suppressed popups above follow. Ids are negative and
 * far from the compositor's D-Bus ids (which start at 1 and climb), so a
 * shell toast can never be mistaken for an application's notification or
 * answered on its behalf; dismissing or expiring one drops it locally
 * only, since a negative id cannot deserialize into the `u32`
 * `notification.dismiss`/`notification.expire` fields and there is no
 * sender to tell. */
const LOW_BATTERY_THRESHOLDS = [
  { pct: 15, state: 'low', summary: 'Battery low' },
  { pct: 5, state: 'critical', summary: 'Battery critical' },
];
const lowBatteryWarned = new Set();
/* The card each threshold's toast is on screen in, by threshold state — the
   id `warnLowBattery` handed `showNotification`, remembered so recovering
   above the threshold can take that toast away. Without it the id was
   thrown away when the toast fired, and the `timeout: 0` toast could
   never be reached again: it stayed on screen after the charge came back,
   stale percentage and all, permanently holding its slot under the popup
   cap. An id whose toast was suppressed or dismissed by hand is simply
   absent, see dropLowBatteryToast. */
const lowBatteryToastIds = new Map();
let lowBatteryToastId = -1;

/* UPower's seconds-to-empty as a short phrase: "about 42 minutes", "about
 * 1h 20m", or '' when the daemon did not report one, which is the honest
 * answer — a number invented from the percentage would be a guess dressed
 * as a reading. */
function batteryTimeRemaining(seconds) {
  if (!Number.isFinite(seconds) || seconds <= 0) return '';
  const mins = Math.round(seconds / 60);
  if (mins < 60) return `about ${mins} minute${mins === 1 ? '' : 's'}`;
  const hours = Math.floor(mins / 60);
  const rest = mins % 60;
  return rest ? `about ${hours}h ${rest}m` : `about ${hours}h`;
}

/* One check per power sample, driven by `applyPower` (power.js) rather
   than by the widget's paint, so a laptop with no battery widget on the
   bar still warns. Takes no argument: it reads `powerState` itself, which
   is the sample `applyPower` has just stored, and folds the no-battery
   case in here — forget every threshold and take their toasts down, so a
   battery that comes back starts unfired rather than carrying warnings
   from a previous device. That re-arm lived in `batteryText` while the
   widget was the only caller; `batteryText` now only formats. */
function checkLowBattery() {
  const bat = powerState?.batteries?.[0];
  if (!bat || !(bat.percentage >= 0)) {
    lowBatteryWarned.clear();
    for (const t of LOW_BATTERY_THRESHOLDS) dropLowBatteryToast(t.state);
    return;
  }
  /* Only a battery that is actually draining warns. Charging, full or an
     unknown state at 4% is a machine plugged in or a reading nobody should
     act on; the thresholds re-arm below either way, so the next discharge
     starts clean. */
  const discharging = bat.state === 'discharging';
  for (const t of LOW_BATTERY_THRESHOLDS) {
    if (bat.percentage > t.pct) {
      /* Back above the line: re-arm, so the next crossing warns again, and
         take the toast that crossing fired off the screen — it is a
         `timeout: 0` card, so nothing else would ever remove it, and it
         would go on reporting the percentage it fired at long after the
         charge had recovered. */
      lowBatteryWarned.delete(t.state);
      dropLowBatteryToast(t.state);
      continue;
    }
    if (!discharging || lowBatteryWarned.has(t.state)) continue;
    lowBatteryWarned.add(t.state);
    warnLowBattery(bat, t);
  }
}

/* Take one threshold's toast off the screen, if it is still there.

   The shell-local twin of `dropNotification` (notifications.js): that is the
   call that removes the card and frees its popup-cap slot, and it answers
   nothing to a sender — `expired: false`, so no `notification.expire` goes
   back for an id nobody owns. It is a no-op for an id already gone — a toast
   the user dismissed by hand, one suppression took while DND or a fullscreen
   window was up, or one a grouped card left with early — so it can be called
   on every recovery sample without knowing which. Guarded like
   `warnLowBattery`: notifications.js loads after bar.js, so the lookup is at
   call time, and a bar drawn before it exists drops nothing rather than
   throwing into the sample that paints it. */
function dropLowBatteryToast(state) {
  const id = lowBatteryToastIds.get(state);
  if (id === undefined) return;
  lowBatteryToastIds.delete(state);
  if (typeof dropNotification === 'function') dropNotification(id, false);
}

/* `dropLowBatteryToast`, for a removal notifications.js drove itself: a
   threshold's toast dismissed by hand, taken off by suppression, or evicted
   under the popup cap must not leave its id in `lowBatteryToastIds` for a
   later recovery to drop again. A recovery calling `dropNotification` on an
   id already gone is a no-op, so this is tidiness rather than correctness —
   but it keeps the map to toasts actually on screen, and it is what lets
   `dropNotification`'s own bookkeeping stay in one place. Called from the
   removal routes in notifications.js, which is why it is defined down here
   with the other battery state rather than beside them: notifications.js
   loads after bar.js, so the lookup is at call time either way. */
function forgetLowBatteryToast(id) {
  for (const [state, toastId] of lowBatteryToastIds) {
    if (toastId === id) lowBatteryToastIds.delete(state);
  }
}

function warnLowBattery(bat, threshold) {
  /* notifications.js loads after bar.js, so showNotification is read at
     call time, not captured at load — by the time a battery sample can
     arrive every script is in. Guarded anyway: a bar drawn before the
     notification code exists warns about nothing rather than throwing
     into the sample that paints it. */
  if (typeof showNotification !== 'function') return;
  const pct = Math.round(bat.percentage);
  const left = batteryTimeRemaining(bat.time_to_empty);
  const body = left ? `${pct}% — ${left} remaining` : `${pct}% remaining`;
  /* Remembered under the threshold, so recovering above it can take this
     card down (see dropLowBatteryToast). Even when the toast ends up
     suppressed or filtered, the id is kept: dropNotification on an id that
     is not on screen is a no-op, and the map entry is forgotten on the
     first recovery sample either way. */
  const id = lowBatteryToastId--;
  lowBatteryToastIds.set(threshold.state, id);
  showNotification({
    id,
    app_name: 'Viewport',
    icon: '',
    summary: threshold.summary,
    body,
    urgency: threshold.state === 'critical' ? 2 : 1,
    /* Never expires on its own: a warning that has already fired once per
       discharge is worth leaving on screen until it is acted on or the
       charge recovers, not timing out in five seconds. */
    timeout: 0,
    actions: [],
    at: 0,
  });
}

/* The media widget: cover, what is playing, and the buttons the player says
 * it will honour.
 *
 * Buttons rather than a string, because a track is something you skip rather
 * than read — and only the ones the player answers for: `can_pause` is false
 * on a live stream that can only be stopped, and a button that does nothing is
 * worse than no button.
 *
 * Kept and updated in place like everything else on the bar. A player that
 * reports its position sends an update every second, and rebuilding four
 * elements on each one would be a composited frame per second for a title that
 * has not changed. */
function syncMprisWidget(el) {
  const player = mprisPlayer;
  if (!player) {
    /* Nothing playing: the widget collapses through `.module:empty`, exactly
       as a disk widget with no mount does. The cached parts go with the
       children: leaving them behind would have `need` hand back detached
       nodes the next time a player appears, so the widget stayed empty for
       the rest of the session. */
    if (el.children.length) el.replaceChildren();
    if (el.textContent !== '') el.textContent = '';
    el._mpris = undefined;
    return;
  }

  const parts = el._mpris ?? (el._mpris = {});
  const need = (key, tag, className) => {
    let node = parts[key];
    if (node === undefined) {
      node = parts[key] = document.createElement(tag);
      node.className = className;
    }
    /* Appended when missing as well as when new: anything that clears the
       widget out from under the cache detaches the node, and writing into a
       detached element is a widget that silently stops updating. */
    if (node.parentNode !== el) el.append(node);
    return node;
  };

  /* Order matters and the elements are appended once, so they are built in
     the order they are drawn: cover, previous, play, next, then the text. The
     cover is created even with no art, and hidden, so that art arriving on a
     later update is drawn in front of the text rather than after it. */
  const cover = need('cover', 'img', 'mpris-art');
  /* Through the same allowlist as the tray's icons — see safeImageUrl. The
     player's art is its own `https://` URL or a `data:` one the compositor
     built; anything else is no cover, hidden exactly as an absent one is. */
  const art = safeImageUrl(player.art);
  if (art && cover.src !== art) cover.src = art;
  if (cover.hidden !== !art) cover.hidden = !art;

  const previous = need('previous', 'button', 'mpris-button');
  setModule(previous, '󰒮');
  if (previous.hidden !== !player.can_go_previous) {
    previous.hidden = !player.can_go_previous;
  }

  const play = need('play', 'button', 'mpris-button');
  /* The glyph is what pressing it will do, which is the convention every
     player follows: a paused track shows play. */
  setModule(play, player.status === 'playing' ? '󰏤' : '󰐊');
  const canToggle = player.status === 'playing' ? player.can_pause : player.can_play;
  if (play.hidden !== !canToggle) play.hidden = !canToggle;

  const next = need('next', 'button', 'mpris-button');
  setModule(next, '󰒭');
  if (next.hidden !== !player.can_go_next) next.hidden = !player.can_go_next;

  const label = need('label', 'span', 'mpris-label');
  /* A title, with the artist after it where there is one. A player with
     neither — a browser tab that has published the interface for media it has
     not loaded — is named by the player itself, so the widget still says what
     it is. */
  const title = player.title || player.id;
  setModule(label, player.artist ? `${title} — ${player.artist}` : title);

  const tip = [player.title, player.artist, player.album]
    .filter(Boolean).join('\n');
  if (el.title !== tip) el.title = tip;

  /* Bound once, on the buttons themselves: the widget's own listeners handle
     a click that landed on neither. */
  for (const [key, action] of [['previous', 'previous'], ['play', 'play-pause'],
    ['next', 'next']]) {
    const button = parts[key];
    if (button._wired) continue;
    button._wired = true;
    button.addEventListener('click', (e) => {
      e.stopPropagation?.();
      send({ type: 'mpris.control', action });
    });
  }
}

function renderBarsWidgets() {
  for (const name of outputs.keys()) {
    const output = outputs.get(name);
    if (output) renderBarWidgets(output);
  }
}

/* Weather is fetched by the shell rather than sampled by the compositor: the
 * page can reach the network even where it cannot read /proc. open-meteo has
 * no key and answers from any origin, which is what lets the widget ask it
 * directly. A geocode lookup resolves the location, then the forecast call
 * reads the current conditions. Cached per location so several monitors make
 * one of each per refresh, and a slot is marked in-flight/failed so the
 * periodic modules pass never starts another request. */

const WEATHER_URL = 'https://api.open-meteo.com/v1/forecast';
const WEATHER_REFRESH = 15 * 60 * 1000;
const WEATHER_FAILURE_RETRY = 5 * 60 * 1000;
const weatherCache = new Map(); // location(lower) -> { text, retryAt }

function weatherText(location) {
  const hit = location && weatherCache.get(location.trim().toLowerCase());
  return hit ? hit.text : '';
}

/* The weather widgets standing on a bar that is actually on screen. A default
 * bar draws the shared `bar_widgets`; a per-output `bar_items` override
 * replaces them with its own list. A hidden bar draws neither, so neither
 * needs a fetch or a timer while it is down — the reveal asks again through
 * onBarReveal() below. */
function weatherDefsOnScreen() {
  const defs = [];
  for (const output of outputs.values()) {
    if (!barOnScreen(output)) continue;
    for (const w of (output.barItemsWidgets ?? barWidgets)) {
      if (w && w.type === 'weather' && (w.location || '').trim() !== '') {
        defs.push(w);
      }
    }
  }
  return defs;
}

/* Start a fetch for every weather widget on screen whose slot is ready.
 * Called on config, on a bar reveal, and by the weather timer below. */
function refreshWeather() {
  const now = Date.now();
  for (const w of weatherDefsOnScreen()) {
    const location = (w.location || '').trim();
    const key = location.toLowerCase();
    const hit = weatherCache.get(key);
    if (hit && now < hit.retryAt) continue;
    weatherCache.set(key, { text: '', retryAt: now + WEATHER_REFRESH });
    fetchWeather(location);
  }
  /* No widget on screen clears the timer; that is what skipping a hidden bar
     means for a job with nothing to draw into. */
  armWeatherRefresh();
}

/* The one weather timer. It is armed only while a weather widget is on screen
 * and aimed at the earliest slot's own retryAt rather than at a fixed fifteen
 * minutes: a failed fetch backs off five minutes, a successful one fifteen,
 * and the cache that owns those deadlines is what the timer is read from. */
let weatherTimer = null;

function armWeatherRefresh() {
  if (weatherTimer !== null) {
    clearTimeout(weatherTimer);
    weatherTimer = null;
  }
  const defs = weatherDefsOnScreen();
  if (defs.length === 0) return;
  const now = Date.now();
  let at = Infinity;
  for (const w of defs) {
    const key = (w.location || '').trim().toLowerCase();
    const hit = weatherCache.get(key);
    /* Never fetched: refresh on the next turn rather than waiting out a
       timer for an answer that was never asked for. */
    if (!hit) { at = now; break; }
    if (hit.retryAt < at) at = hit.retryAt;
  }
  weatherTimer = setTimeout(() => {
    weatherTimer = null;
    refreshWeather();
  }, Math.max(0, at - now));
}

/* Called from geometry.js when a bar has just come back on screen. A hidden
 * bar's timers were cleared — there was nothing on screen to update — so the
 * reveal is where both jobs are asked for again: a fetch that fell due while
 * the bar was down starts now, and the clock's boundary is put back. */
function onBarReveal() {
  refreshWeather();
  armClockTick();
}

function fetchWeather(location) {
  const key = location.toLowerCase();
  geocode(location)
    .then(([lat, lon]) =>
      fetch(`${WEATHER_URL}?latitude=${lat}&longitude=${lon}&current=temperature_2m,weather_code`),
    )
    .then((r) => (r.ok ? r.json() : Promise.reject(new Error(String(r.status)))))
    .then((data) => {
      const c = data && data.current;
      const text = c ? weatherLine(c.weather_code, c.temperature_2m) : '';
      weatherCache.set(key, { text, retryAt: Date.now() + WEATHER_REFRESH });
      renderBarsWidgets();
      /* The answer moved the slot's deadline; aim the one timer at it. */
      armWeatherRefresh();
    })
    .catch(() => {
      /* Leave the slot failed so we retry in a few minutes rather than on
         every sample tick. */
      weatherCache.set(key, { text: '', retryAt: Date.now() + WEATHER_FAILURE_RETRY });
      armWeatherRefresh();
    });
}

function geocode(location) {
  return fetch(
    `https://geocoding-api.open-meteo.com/v1/search?name=${encodeURIComponent(location)}&count=1&language=en&format=json`,
  )
    .then((r) => (r.ok ? r.json() : Promise.reject(new Error(String(r.status)))))
    .then((data) => {
      const hit = data && data.results && data.results[0];
      if (!hit) throw new Error(`weather: no match for "${location}"`);
      return [hit.latitude, hit.longitude];
    });
}

/* What the widget draws: the condition first and the temperature after it,
 * like every other widget on the bar — the glyph says what the number is
 * about, so it reads as a label rather than as a unit stuck on the end. A code
 * with no glyph of its own leaves the temperature on its own rather than
 * behind a leading space. */
function weatherLine(code, celsius) {
  return `${condition(code)} ${Math.round(celsius)}°C`.trim();
}

/* WMO weather codes to a short condition, matching what a temperature is not
 * enough to say. */
function condition(code) {
  if (code === 0) return '☀';
  if (code === 1 || code === 2) return '◐';
  if (code === 3) return '☁';
  if (code >= 45 && code <= 48) return '🌫';
  if (code >= 51 && code <= 67) return '🌧';
  if (code >= 71 && code <= 77) return '❄';
  if (code >= 80 && code <= 82) return '🌧';
  if (code >= 95) return '⛈';
  return '';
}

function renderBars() {
  for (const name of outputs.keys()) renderBar(name);
  /* The panel-drive widget samples on its own timer; start it when a bar asks
     for it and stop it when none does. Defined in panel.js, which loads after
     this file, so the call is guarded. */
  if (typeof syncPanelWidget === 'function') syncPanelWidget();
}

function renderBarsModules() {
  for (const name of outputs.keys()) renderBarModules(name);
}

/* The clock's text is clockText() in calendar.js, with the calendar it opens:
 * the module and the grid have to agree about the locale, so they are decided
 * in one place rather than in two that could drift.
 *
 * The tick redraws the clock, the lock screen and the calendar's "today", and
 * nothing else. It is no longer a one-second interval: armClockTick below aims
 * it at the next boundary the displayed format can actually change at, so a
 * minute clock costs one wake a minute while a format that shows seconds still
 * ticks every second.
 *
 * It used to call renderBars(), which is not cheap: the chrome half rebuilds
 * the workspace buttons and the taskbar with replaceChildren(), allocating
 * every element and rebinding every click listener. Once a second, on every
 * output, whether or not the bar was even on screen — and since every shell
 * repaint is a composited frame, an idle machine with the bar hidden was still
 * painting the desktop 86,400 times a day to redraw a string that changes
 * hourly.
 *
 * A hidden bar, or a bar whose `bar_items` override left no clock standing, is
 * skipped before the text is formatted at all. The text itself is cached by
 * the boundary it was formatted for, so this pass and the status samples
 * between ticks reuse one string. */
function renderClocks() {
  let text = null;
  for (const output of outputs.values()) {
    const el = output.modules.clock;
    if (!el || !barOnScreen(output)) continue;
    if (text === null) text = clockTextCached(new Date());
    if (el.textContent !== text) el.textContent = text;
  }
  /* And the calendar under it, if one is open, which almost always does
     nothing — see refreshCalendarDay in calendar.js for the one moment a day
     it does something. The tick is where midnight has to be noticed, and
     toggleCalendar arms the timer for it while a calendar is up. */
  refreshCalendarDay();
  if (typeof notifyShellExtensionsState === 'function') {
    notifyShellExtensionsState();
  }
}

/* Whether an output's bar is actually on screen: neither toggled off nor
 * auto-hidden, and not covered by a fullscreen window. These are the two
 * classes geometry.js toggles when it lays the bar out. */
function barOnScreen(output) {
  const el = output.el;
  if (!el) return false;
  return !el.classList.contains('bar-hidden')
    && !el.classList.contains('has-fullscreen');
}

/* Whether any bar on screen carries a clock module. A `bar_items` override
 * draws exactly the modules it names, so a bar can be up with no clock. */
function anyBarClockOnScreen() {
  for (const output of outputs.values()) {
    if (output.modules && output.modules.clock && barOnScreen(output)) {
      return true;
    }
  }
  return false;
}

/* The wall-clock time the displayed text next changes at, for a format whose
 * finest field resolves to `unit` milliseconds. Floored from the wall clock
 * and added to, rather than counted down from the last tick: a late timer — a
 * suspend, a throttled background page — schedules from where the clock
 * actually is, not from where it was when the timer was asked for. */
function nextClockBoundary(now, unit) {
  return (Math.floor(now / unit) + 1) * unit;
}

/* Local midnight, when the open calendar's "today" can stop being true. Local
 * for the same reason calendarDayKey is. */
function nextCalendarMidnight(now) {
  const date = new Date(now);
  return new Date(date.getFullYear(), date.getMonth(), date.getDate() + 1)
    .getTime();
}

function earliestBoundary(a, b) {
  return a === null || b < a ? b : a;
}

/* The next moment the shell's one periodic tick has anything to do, or null
 * when it does not: a visible bar clock (a second boundary when the format
 * shows seconds, a minute otherwise), a minute while the lock screen is up —
 * its clock is minute-precision — and local midnight while the calendar is
 * open, so refreshCalendarDay can notice the day change. */
function nextClockTickAt(now = Date.now()) {
  let at = null;
  if (anyBarClockOnScreen()) {
    at = nextClockBoundary(now, clockShowsSeconds() ? 1000 : 60000);
  }
  if (lockIsUp()) at = earliestBoundary(at, nextClockBoundary(now, 60000));
  if (calendarOpen) at = earliestBoundary(at, nextCalendarMidnight(now));
  return at;
}

let clockTickTimer = null;
let clockTickAt = 0;

/* Arm the one clock/lock/calendar tick at the earliest boundary actually
 * needed, and clear it when nothing needs it. Called from every bar layout
 * render (a reveal or a hide is an edge the timer has to follow), from config
 * changes, from the lock screen and from the calendar opening or closing.
 *
 * Keeping a timer already aimed at the same boundary is what makes it safe to
 * call from a render pass: a status sample must not reset the pending timer. */
function armClockTick() {
  const at = nextClockTickAt();
  if (at !== null && clockTickTimer !== null && clockTickAt === at) return;
  if (clockTickTimer !== null) {
    clearTimeout(clockTickTimer);
    clockTickTimer = null;
  }
  clockTickAt = at ?? 0;
  if (at === null) return;
  clockTickTimer = setTimeout(clockTick, Math.max(0, at - Date.now()));
}

/* One pass of the shell's periodic work. A late timer formats against the new
 * wall clock and then arms the next boundary from that same clock; nothing
 * counts down the delay it originally asked for, so there is no drift to catch
 * up and a suspend cannot leave the displayed minute behind. */
function clockTick() {
  clockTickTimer = null;
  clockTickAt = 0;
  renderClocks();
  renderLockClocks();
  armClockTick();
}


/* ------------------------------------------------------------------------
 * The keys, on an empty desktop
 *
 * The tutorial under the mark, filled in from the keymap the compositor sent.
 *
 * From the compositor and not from a table here, because the keymap is not
 * knowable from this side: a few chords exist only in one layout — the strip's
 * consume and expel, solar's spin, the canvas's pan — and a config file may
 * add its own or shadow any of them. A list written here would be describing a
 * keyboard nobody has, and would be wrong in exactly the case someone is most
 * likely to be reading it: a layout they have just switched to.
 * --------------------------------------------------------------------- */

/* Every chord the compositor will act on, as { chord, action, mode }. Replaced
 * whole on each `config`, which is sent on connect and on reload. */
let keybinds = [];
/* The serialised binds last applied, so an unchanged Config reply does not
 * even allocate the filtered copy. */
let keybindsSignature = null;
/* The visible (non-mode) copy and its serialised signature, rebuilt only when
 * `keybinds` itself is replaced. A Config reply to every output.layout used to
 * filter and stringify the whole keymap twice each time even when unchanged. */
let keybindsShownFor = null;
let keybindsShown = [];
let keybindsShownSignature = '';

/* Fill in every output's tutorial.
 *
 * The ordinary keymap only. A binding mode is a second keymap that is not
 * active — resize mode's `h` is not a key you can press right now — and listing
 * the two together on an empty desktop says that Mod4+h and h do the same
 * thing, which they do not.
 *
 * Nothing is dropped beyond that. A cheat sheet that decides which of your
 * bindings are worth mentioning is one you cannot trust when the key you are
 * looking for is not on it. */
function renderKeybinds() {
  if (keybinds.length === 0) return;

  if (keybindsShownFor !== keybinds) {
    keybindsShown = keybinds.filter((bind) => !bind.mode);
    keybindsShownFor = keybinds;
    keybindsShownSignature = JSON.stringify(keybindsShown);
  }
  const shown = keybindsShown;
  if (shown.length === 0) return;

  /* A Config arrives after every layer-shell change (`output.layout` sends
   * view.query), and the keymap almost never moves. Key the tutorial rows by
   * the visible bindings so an unchanged keymap leaves every `.key` node in
   * place; a newly created output has no marker yet and still gets its rows. */
  const signature = keybindsShownSignature;

  for (const [, output] of outputs) {
    const el = output.emptyEl?.querySelector('.keys');
    if (!el) continue;
    if (el._keybindsSignature === signature) continue;
    el._keybindsSignature = signature;

    el.replaceChildren();
    for (const bind of shown) {
      const row = document.createElement('div');
      row.className = 'key';

      const chord = document.createElement('kbd');
      chord.textContent = bind.chord;
      const what = document.createElement('span');
      /* A binding's own description when the config file gave one — Hyprland's
         `bindd` — and the raw action otherwise, which is what every binding
         without one still shows. */
      what.textContent = typeof bind.description === 'string'
        && bind.description.trim() !== '' ? bind.description : bind.action;

      row.append(chord, what);
      el.append(row);
    }
  }
}
