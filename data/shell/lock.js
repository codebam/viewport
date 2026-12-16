/* SPDX-License-Identifier: MIT
 *
 * The lock screen: the clock, the password box, and the way back in.
 *
 * Every other modal surface here is a convenience — the launcher, the power
 * menu, the notification centre. This one is the only thing standing between
 * somebody walking past the desk and everything on it, and that changes two
 * rules about how it is written.
 *
 * The first is that it must cover *everything*, opaquely, across every
 * monitor. While the session is locked the compositor draws this page's buffer
 * and nothing else — no windows, no layer surfaces, no wallpaper — so whatever
 * `#lock` does not cover is the desktop underneath showing through: the bar,
 * the taskbar with every window's title in it, whatever the notification
 * centre last had. `#lock` is `position: fixed`, spans the whole layout, and
 * its background is a solid colour with nothing translucent anywhere in it.
 * See shell.css, which says the same thing next to the rule.
 *
 * The second is that the compositor does not trust it, and this file is
 * written to be worth the little trust it does get. Nothing of this page
 * reaches a locked screen until `session.lock.drawn` has been sent *and* a
 * frame has been painted after it — see `lock_screen_is_drawing` in
 * `crates/viewport/src/handlers/session_lock.rs` for why both halves are
 * needed. That is what `lockAnnounceDrawn` below is for, and why it waits two
 * animation frames rather than sending from the handler: the second frame
 * callback runs after the frame the lock screen was rendered into has been
 * submitted, so every buffer the compositor sees after the message has this
 * screen in it and none of them has the desktop.
 *
 * Nothing here decides whether the session is locked, whether a password was
 * right, or when it is over. All three are the compositor's, because a page
 * that could decide any of them would be a lock screen that a page bug could
 * open.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

/* Which lock is on screen, or null when the session is not locked. It comes
   from the compositor and goes back out on every message, so a page that
   restarted mid-lock cannot answer for the lock before it. */
let lockGeneration = null;
/* Whether the compositor can check a password at all. False is a machine
   whose libpam would not load: the box is still drawn, because a lock screen
   that vanishes when it cannot authenticate is not a lock screen, but it says
   what has happened rather than swallowing every attempt in silence. */
let lockCanAuthenticate = true;
/* What is in the box. Kept here rather than read back off the input because
   the input is rebuilt on every render — a monitor coming or going redraws
   the whole screen — and a half-typed password must survive that. */
let lockPassword = '';
/* The last refusal, in the compositor's words (which are PAM's). */
let lockError = '';
/* An attempt is with PAM. The box is disabled while it is: the answer takes
   as long as the stack takes, and a second Enter is dropped by the compositor
   anyway, so saying so is better than looking broken. */
let lockBusy = false;
/* The password input on the output being looked at, for focus and for the
   clock tick to leave alone. */
let lockInputEl = null;
/* The form that input lives in, so the paint handshake can tell "focus fell
   off the page" from "somebody tabbed to Unlock" and only put the caret back
   in the first case. */
let lockFormEl = null;
/* The clock elements, one per output, so the tick can write them without
   rebuilding the screen on every tick. */
let lockClockEls = [];
/* What `renderLockScreen` built its panes from: the output names, their
   rectangles and which one is being looked at. Compared on every
   `output.layout`, so a layout that changed nothing does not take the caret
   out of the box — see refreshLockScreenForLayout. */
let lockLayoutKey = null;
/* The live region and the words last put in it. Kept across renders because
   `renderLockScreen` rebuilds the panes on every state change: a region that
   was rebuilt with them would be new to the accessibility tree at the exact
   moment its text arrived, and a reader that has not seen the region before
   has nothing to announce into. The element is made once and moved, and only
   its text changes. */
let lockAnnounceEl = null;
let lockAnnounceText = '';

/* Whether the lock screen is up. Read by bar.js's tick and by commands.js. */
function lockIsUp() {
  return lockGeneration !== null;
}

/* The compositor says the session is locked and this page draws the screen. */
function applySessionLock(generation, canAuthenticate) {
  const fresh = lockGeneration !== generation;
  lockGeneration = generation;
  lockCanAuthenticate = canAuthenticate !== false;
  if (fresh) {
    /* A new lock starts empty. Carrying a half-typed password across one
       would mean a password typed at a screen somebody else was looking at. */
    lockPassword = '';
    lockError = '';
    lockBusy = false;
    /* A new lock is news even when the last one ended with the same words,
       so the announcement below is written into an empty region. */
    lockAnnounceText = '';
    if (lockAnnounceEl) lockAnnounceEl.textContent = '';
  }
  /* The keyboard has to be able to come up *over* this, and it normally sits
     below the pickers for reasons that stop applying the moment there are no
     pickers. See the `:root.locked` rule in shell.css. */
  document.documentElement?.classList?.add('locked');
  /* A translucent lock screen shows the wallpaper through a scrim; the CSS
     hides the desktop furniture while locked so nothing sensitive shows
     through. Off (the default) keeps the opaque cover. See shell.css. */
  document.documentElement?.classList?.toggle(
    'lock-transparent', typeof lockTransparent !== 'undefined' && lockTransparent);
  renderLockScreen();
  if (typeof syncExtensionOverlays === 'function') syncExtensionOverlays();
  /* The lock clock is minute-precision, and a session with no bar clock and
     no calendar would otherwise have no reason to keep the one tick armed. */
  armClockTick();
  lockAnnounceDrawn(generation);
}

/* The compositor says it is over. */
function applySessionUnlock() {
  lockGeneration = null;
  lockPassword = '';
  lockError = '';
  lockBusy = false;
  lockInputEl = null;
  lockFormEl = null;
  lockClockEls = [];
  lockLayoutKey = null;
  /* Nothing of this screen is left to announce, and its words must not be
     read out at whatever gets the reader's attention next. */
  lockAnnounceText = '';
  if (lockAnnounceEl) lockAnnounceEl.textContent = '';
  lockEl.replaceChildren();
  lockEl.hidden = true;
  document.documentElement?.classList?.remove('locked');
  document.documentElement?.classList?.remove('lock-transparent');
  if (typeof syncExtensionOverlays === 'function') syncExtensionOverlays();
  /* The lock's claim on the tick is over; a visible bar clock (or an open
     calendar) takes it back if it needs one. */
  armClockTick();
  /* The keyboard came up for the password box and has no reason to stay. A
     desk with a hardware keyboard never saw it; a desk without one is looking
     at half its screen taken by a keyboard over a desktop it can now use. */
  if (typeof oskPinned !== 'undefined' && oskPinned) {
    oskPinned = false;
    syncOskVisibility();
  }
  /* Re-measure and re-sync the desktop now that the lock screen is down:
     anything laid out or suppressed while locked — floating bar overlays,
     DPMS output replugs, or a custom theme that hid `.windows` — must recover
     immediately on unlock rather than waiting for the next key or relayout. */
  if (typeof relayoutAll === 'function') relayoutAll();
}

/* PAM said no. */
function applySessionLockError(generation, message) {
  if (generation !== lockGeneration) return;
  lockBusy = false;
  lockError = typeof message === 'string' && message ? message : 'Wrong password.';
  /* Cleared, not kept: retyping over a wrong password one character at a time
     is how a second wrong password happens. */
  lockPassword = '';
  renderLockScreen();
}

/* Tell the compositor the lock screen has been painted.
 *
 * Two frames, not one, and not a `setTimeout`. The first callback runs before
 * the frame this render belongs to has been composited; the second runs after
 * it has been submitted, which is the earliest moment at which "there is a
 * buffer with the lock screen in it" is true. The compositor requires a frame
 * to land after this message before it will draw any of this page — so sending
 * it early does not open anything, it only means the message is ignored until
 * the *next* frame, and sending it late is a black screen for as long as it
 * takes. Two frames is the smallest wait that is honest.
 *
 * Guarded on the generation because the answer travels: a lock that ended
 * while these two frames were pending must not be answered for. */
function lockAnnounceDrawn(generation) {
  const announce = () => {
    if (lockGeneration !== generation) return;
    /* By the second frame the compositor has taken the keyboard for the
       shell and the page has painted into the buffer that will be shown. If
       the engine dropped DOM focus during that switch, put it back in the
       box before saying the frame is ready; if somebody already moved to
       another control in the form, leave them there. */
    recoverLockInputFocus();
    send({ type: 'session.lock.drawn', generation });
  };
  if (typeof requestAnimationFrame === 'function') {
    requestAnimationFrame(() => requestAnimationFrame(announce));
  } else {
    /* No animation clock — the test harness, and any engine that does not
       give the page one. The message is still sent, because the alternative
       is a lock screen that never appears at all. */
    announce();
  }
}

/* The one thing on this screen there is no way to see: what the lock is
 * doing.
 *
 * A reader is told the state the screen is in — locked, checking a password,
 * refused — in the same words the visible message uses. The clock is marked
 * presentational because it is drawn large for somebody looking at the
 * screen; its time is carried in the locked announcement instead, so a
 * reader gets it once rather than every minute the tick rewrites it.
 *
 * The element is built once and appended by `lockForm`, so it survives the
 * rebuild a refusal or a monitor change causes; see `lockAnnounceEl`. The
 * clear-then-write is deliberate: writing the text a region already holds is
 * not a change, and two refusals in the same words have to be two
 * announcements or the second one is silent.
 */
function lockAnnounceElement() {
  if (lockAnnounceEl) return lockAnnounceEl;
  const el = document.createElement('div');
  el.className = 'lock-announce';
  el.setAttribute('role', 'status');
  el.setAttribute('aria-live', 'polite');
  el.setAttribute('aria-atomic', 'true');
  /* Visually hidden without reaching into shell.css: this is text for the
     reader, not for the screen. The pane it sits in has room for a clock, a
     password box and nothing else. */
  el.style.position = 'absolute';
  el.style.width = '1px';
  el.style.height = '1px';
  el.style.margin = '-1px';
  el.style.padding = '0';
  el.style.border = '0';
  el.style.overflow = 'hidden';
  el.style.clip = 'rect(0 0 0 0)';
  el.style.whiteSpace = 'nowrap';
  lockAnnounceEl = el;
  return el;
}

/* What the lock screen is doing, in a sentence. */
function lockAnnouncementText() {
  if (!lockCanAuthenticate) {
    return 'Session locked. This session cannot check a password. Switch to another VT to get back in.';
  }
  if (lockError) return lockError;
  if (lockBusy) return 'Checking password.';
  return `Session locked at ${lockTimeText()}. Enter your password to unlock.`;
}

/* Say the current state, unless it is the state already said. */
function announceLockState() {
  const el = lockAnnounceElement();
  const next = lockAnnouncementText();
  if (next === lockAnnounceText) return;
  lockAnnounceText = next;
  el.textContent = '';
  const write = () => {
    if (lockAnnounceText === next) el.textContent = next;
  };
  if (typeof requestAnimationFrame === 'function') {
    /* After the pane this text belongs to has been attached: a region that is
       filled before it is in the tree announces nothing in a real reader. */
    requestAnimationFrame(write);
  } else {
    write();
  }
}

/* Try the password that is in the box. */
function lockSubmit() {
  if (!lockIsUp() || lockBusy) return;
  if (!lockPassword) return;
  lockBusy = true;
  lockError = '';
  send({ type: 'session.unlock', generation: lockGeneration, password: lockPassword });
  renderLockScreen();
}

/* The clock, in the two lines a lock screen shows it in: the time large, the
 * date under it. Deliberately not bar.js's `clockText`, which is one line with
 * a glyph in front of it for a 12-pixel-high bar module. */
function lockTimeText(now = new Date()) {
  const text = clockFormat(now, {
    hour: '2-digit',
    minute: '2-digit',
    ...clockHourOptions(),
  });
  if (text !== null) return text;
  if (clockConfig.hour12 === true) {
    const h24 = now.getHours();
    const h12 = h24 % 12 || 12;
    return `${String(h12).padStart(2, '0')}:${String(now.getMinutes()).padStart(2, '0')} ${h24 < 12 ? 'AM' : 'PM'}`;
  }
  return `${String(now.getHours()).padStart(2, '0')}:${String(now.getMinutes()).padStart(2, '0')}`;
}

function lockDateText(now = new Date()) {
  const text = clockFormat(now, {
    weekday: 'long',
    month: 'long',
    day: 'numeric',
  });
  if (text !== null) return text;
  return `${CLOCK_DAYS_LONG[now.getDay()]}, ${CLOCK_MONTHS_LONG[now.getMonth()]} ${now.getDate()}`;
}

/* Put keyboard focus in the password box, now that it is attached to the
 * document. `focus()` on a detached node is a no-op in a browser, which is
 * why the call at the end of `lockForm` (before the form was appended) never
 * gave the box the caret. Called after every render, so a rebuild — a
 * refusal, a layout change, a monitor going away — focuses the new input
 * instead of leaving keyboard events on the document body. */
function focusLockInput() {
  if (!lockIsUp()) return;
  const input = lockInputEl;
  if (!input || input.disabled) return;
  input.focus?.();
}

/* Whether `node` is inside the current lock form. */
function lockFocusInForm(node) {
  for (let el = node; el; el = el.parentElement) {
    if (el === lockFormEl) return true;
  }
  return false;
}

/* Recover focus only when it fell off the page (or to another surface) — not
 * when the person tabbed or clicked to another control. */
function recoverLockInputFocus() {
  if (!lockIsUp() || !lockInputEl || lockInputEl.disabled) return;
  const active = typeof document !== 'undefined' ? document.activeElement : null;
  if (active === lockInputEl) return;
  if (lockFocusInForm(active)) return;
  lockInputEl.focus?.();
}

/* The whole of what a pane's placement is built from: every output's name and
 * rectangle, and which output the box goes on. Sorted because the compositor's
 * output order is not a property of the layout. */
function lockLayoutKeyNow() {
  const parts = [];
  for (const [name, output] of [...outputs.entries()]
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) {
    const rect = output.rect;
    parts.push(rect
      ? `${name}:${rect.x},${rect.y},${rect.width},${rect.height}`
      : name);
  }
  return `${activeOutputName() ?? ''}|${parts.join(';')}`;
}

/* The output layout moved while the session is locked.
 *
 * A lock screen is rendered once per lock, from the outputs as they stand at
 * that moment, and nothing re-sends the lock when a monitor comes or goes —
 * Rust re-announces it only from a session query, and a monitor on a
 * DisplayPort connector drops and reconnects on every wake. So the panes have
 * to follow `output.layout` here, or the password box ends up off every
 * visible output and the only way back in is another VT.
 *
 * The layout key makes this a redraw only when the placement actually
 * changed: every layer surface arriving or leaving announces the layout too,
 * and rebuilding the form on each of those would take the caret out of a
 * half-typed password for no reason. */
function refreshLockScreenForLayout() {
  if (!lockIsUp()) return;
  if (lockLayoutKeyNow() === lockLayoutKey) return;
  renderLockScreen();
}

/* Called from bar.js's one boundary-scheduled tick so an idle machine has one
 * timer rather than two — see the note on `renderClocks` there, and the rule
 * in shell.md that nothing here repeats for ever. It is minute-precision by
 * construction, and the scheduler arms a minute boundary while a lock is up.
 * Writes text and nothing else: rebuilding the screen once a minute would take
 * the focus off the password box each time, which is unusable. */
function renderLockClocks() {
  if (!lockIsUp()) return;
  const now = new Date();
  const time = lockTimeText(now);
  const date = lockDateText(now);
  for (const { timeEl, dateEl } of lockClockEls) {
    if (timeEl && timeEl.textContent !== time) timeEl.textContent = time;
    if (dateEl && dateEl.textContent !== date) dateEl.textContent = date;
  }
}

/* Build the whole thing: one pane per monitor, the password box on the one
 * being looked at.
 *
 * A pane on every output rather than one dialog on the active one, which is
 * what every other picker here does. Two reasons, and they are both about what
 * a locked screen is: a monitor showing nothing at all reads as a monitor that
 * has died, and — more to the point — the compositor draws this page's buffer
 * across the whole layout while locked, so a pane that is not there is not a
 * dark screen, it is the desktop. `#lock` covers that on its own, but the pane
 * is what makes each screen say what has happened. */
function renderLockScreen() {
  if (!lockIsUp()) return;
  lockLayoutKey = lockLayoutKeyNow();
  lockEl.replaceChildren();
  lockEl.hidden = false;
  lockInputEl = null;
  lockFormEl = null;
  lockClockEls = [];

  const active = activeOutputName();
  const now = new Date();
  const time = lockTimeText(now);
  const date = lockDateText(now);
  /* An output list that has not arrived yet — a page that started while the
     session was already locked — still gets one pane, over the whole layout.
     A lock screen with no clock is worth more than no lock screen. */
  const panes = outputs.size > 0 ? [...outputs.entries()] : [[null, null]];

  for (const [name, output] of panes) {
    const pane = document.createElement('div');
    pane.className = 'lock-pane';
    dockToOutput(pane, output);

    const timeEl = document.createElement('div');
    timeEl.className = 'lock-time';
    timeEl.textContent = time;
    /* The clock is drawn, not read out. The time it shows goes to a reader
       once, in the announcement below, rather than every minute the tick
       rewrites these two lines. */
    timeEl.setAttribute('aria-hidden', 'true');
    const dateEl = document.createElement('div');
    dateEl.className = 'lock-date';
    dateEl.textContent = date;
    dateEl.setAttribute('aria-hidden', 'true');
    pane.append(timeEl, dateEl);
    lockClockEls.push({ timeEl, dateEl });

    /* The box goes on one screen. Three password fields showing three
       different halves of the same password is worse than one that has to be
       looked at. */
    if (name === active || name === null) {
      pane.append(lockForm());
    }
    lockEl.append(pane);
  }
  /* After the panes are attached, so the region is in the tree before its
     text changes, and so the password box is in the document before it is
     focused. */
  focusLockInput();
  announceLockState();
}

/* The password box and everything that goes with it. */
function lockForm() {
  const form = document.createElement('div');
  form.className = 'lock-form';

  const input = document.createElement('input');
  input.type = 'password';
  input.className = 'lock-input';
  input.autocomplete = 'off';
  input.spellcheck = false;
  /* A placeholder is a hint, not a name: a reader that falls back to it
     changes its mind about this field the moment the box says "Checking…". */
  input.setAttribute('aria-label', 'Password');
  input.placeholder = lockBusy ? 'Checking…' : 'Password';
  input.disabled = lockBusy;
  input.value = lockPassword;
  input.addEventListener('input', () => {
    lockPassword = input.value ?? '';
  });
  input.addEventListener('keydown', (e) => {
    e.stopPropagation?.();
    /* A held Enter repeats; submitting the password twice would ask the
       seat to unlock twice for one press. */
    if (isRepeatKeydown(e)) return;
    if (isKeyChord(e, 'Enter')) {
      /* Read off the element as well as off the `input` event, because a key
         injected by the on-screen keyboard arrives as a real key press on the
         seat and the two paths have no reason to agree about ordering. */
      lockPassword = input.value ?? lockPassword;
      lockSubmit();
    }
  });
  form.append(input);
  lockInputEl = input;
  lockFormEl = form;

  const unlock = document.createElement('button');
  unlock.type = 'button';
  unlock.className = 'lock-unlock';
  unlock.textContent = 'Unlock';
  unlock.disabled = lockBusy;
  unlock.addEventListener('click', (e) => {
    e.stopPropagation?.();
    lockSubmit();
  });
  form.append(unlock);

  /* The whole reason this screen is drawn here rather than by swaylock: a desk
     with no keyboard can raise one. Offered whenever the on-screen keyboard is
     not switched off outright — including in `manual` mode, where it does not
     raise itself and this is the only thing that would. */
  if (typeof oskMode === 'undefined' || oskMode !== 'off') {
    const keyboard = document.createElement('button');
    keyboard.type = 'button';
    keyboard.className = 'lock-keyboard';
    keyboard.textContent = '⌨';
    keyboard.title = 'On-screen keyboard';
    keyboard.addEventListener('click', (e) => {
      e.stopPropagation?.();
      oskPinned = !oskPinned;
      syncOskVisibility();
      /* Straight back to the box: the keyboard types into whatever the page
         has focused, and that has to be the password field and not the button
         that just raised it. */
      focusLockInput();
    });
    form.append(keyboard);
  }

  const message = document.createElement('div');
  message.className = 'lock-message';
  if (!lockCanAuthenticate) {
    message.classList.add('lock-message-error');
    message.textContent =
      'This session cannot check a password. Switch to another VT to get back in.';
  } else if (lockError) {
    message.classList.add('lock-message-error');
    message.textContent = lockError;
  }
  form.append(message);

  /* The state, for a reader. Kept attached across the rebuilds that a
     refusal or a monitor change causes; `renderLockScreen` fills it once the
     pane is in the tree. */
  form.append(lockAnnounceElement());

  /* Tab cycles the form's own controls and nowhere else: this screen has
     nothing behind it to tab to, and an untrapped Tab would walk the caret
     out of the password box onto whatever the page still holds underneath —
     the desktop is only hidden by the compositor drawing this buffer, not by
     anything the DOM knows about. Escape bubbles to nothing here either:
     there is no dialog to dismiss while locked. */
  form.addEventListener('keydown', (e) => {
    if (e.key !== 'Tab') return;
    e.preventDefault?.();
    const stops = [];
    const walk = (el) => {
      for (const child of el.children ?? []) {
        if (child.hidden) continue;
        const tag = String(child.tagName ?? '').toLowerCase();
        if ((tag === 'button' || tag === 'input' || tag === 'select'
          || tag === 'textarea') && !child.disabled) stops.push(child);
        walk(child);
      }
    };
    walk(form);
    if (stops.length === 0) return;
    const active = typeof document !== 'undefined'
      ? document.activeElement : null;
    let i = stops.findIndex((el) => el === active || el._focused);
    if (i === -1) i = e.shiftKey ? 0 : -1;
    stops[(i + (e.shiftKey ? -1 : 1) + stops.length) % stops.length]
      .focus?.();
  });

  /* Focus is set by `renderLockScreen` after the pane is attached: calling
     `focus()` here would be a no-op on a node that is not in the document
     yet, which is how the lock screen used to come up without the caret in
     the box. */
  return form;
}
