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
/* The clock elements, one per output, so the tick can write them without
   rebuilding the screen on every tick. */
let lockClockEls = [];
/* What `renderLockScreen` built its panes from: the output names, their
   rectangles and which one is being looked at. Compared on every
   `output.layout`, so a layout that changed nothing does not take the caret
   out of the box — see refreshLockScreenForLayout. */
let lockLayoutKey = null;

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
  lockClockEls = [];
  lockLayoutKey = null;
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
    const dateEl = document.createElement('div');
    dateEl.className = 'lock-date';
    dateEl.textContent = date;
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
      lockInputEl?.focus?.();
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

  /* Focused on every render, because the keyboard is on this surface and the
     page decides where in it the keys land. Without it a lock screen that was
     redrawn — a wrong password, a monitor plugged in — silently stops
     accepting typing. */
  input.focus?.();
  return form;
}
