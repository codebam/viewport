/* SPDX-License-Identifier: MIT
 *
 * The notification centre.
 *
 * A notification is a popup and then it is nothing: one that arrived over a
 * fullscreen window, or while the screens were blanked, was never seen and
 * cannot be gone back to. This is where it can be — the list of what has been
 * notified, drawn from the copy the compositor keeps.
 *
 * The copy is the compositor's rather than this page's, and deliberately: the
 * shell is restarted when it crashes and reloaded when its stylesheet changes,
 * and a history kept here would be lost by both. So this file draws a list it
 * is given and sends back two verbs — forget one, forget all. See
 * `notification.list` in docs/ipc.md.
 *
 * The popups themselves are session.js. They are the same notifications and a
 * different job: one is a thing on screen with a timer, this is a record with
 * no timer at all.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

/* Open it, or take it down. Bound to Mod4+Shift+m by default, which arrives
 * here as a shell command — the compositor routes the chord, so opening is
 * never a key handler. Steering inside it is: the centre takes the keyboard
 * on the way up so that the arrow keys reach the rows rather than the window
 * underneath, and hands it back on the way down. See keys.js. */
function toggleNotificationCentre() {
  if (notificationCentreOpen) {
    closeNotificationCentre();
    return;
  }
  notificationCentreOpen = true;
  keyNavOpen('notifications-centre');
  /* Asked for on open rather than kept up to date: the compositor sends the
     history whenever it changes anyway, and a centre that is not on screen has
     no use for it. */
  send({ type: 'notification.list' });
  renderNotificationCentre();
}

function closeNotificationCentre() {
  if (!notificationCentreOpen) return;
  notificationCentreOpen = false;
  keyNavClose('notifications-centre');
  notificationCentreEl.replaceChildren();
  notificationCentreEl.hidden = true;
  setOverlay('notifications-centre', null);
}

/* What the compositor last sent. Drawn only if the centre is open — the
 * message arrives on every notification, and redrawing a hidden element would
 * be a composited frame of the whole desktop per message. */
function applyNotificationHistory(entries) {
  notificationHistory = Array.isArray(entries) ? entries : [];
  if (notificationCentreOpen) renderNotificationCentre();
}

/* How long ago, in the shortest form that is still true.
 *
 * Seconds are not drawn: a message from eleven seconds ago and one from
 * forty are both "just now" to somebody reading a list. Anything older than a
 * day is a date, because "37h" is arithmetic and "Tue 09:14" is a memory.
 *
 * Zero means the notification carries no stamp — an older compositor, or a
 * test that built one by hand — and draws as nothing rather than as 1970. */
function notificationAge(at, now = Date.now()) {
  if (!at) return '';
  const seconds = Math.max(0, Math.floor(now / 1000) - at);
  if (seconds < 60) return 'just now';
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  const when = new Date(at * 1000);
  return when.toLocaleString(undefined, {
    weekday: 'short',
    hour: '2-digit',
    minute: '2-digit',
  });
}

/* One row per notification, newest first, which is the order the compositor
 * keeps them in. Rebuilt rather than synced: this is drawn when it opens and
 * when the history changes under it, not on a timer, and fifty rows is nothing
 * to build. */
function renderNotificationCentre() {
  notificationCentreEl.replaceChildren();
  notificationCentreEl.hidden = false;

  /* Over the output being looked at, for the reason renderClipboard gives:
     the shell is one page spanning the whole layout, so a dialog centred in it
     lands between the monitors rather than on one. */
  const output = outputs.get(activeOutputName());
  if (output?.rect) {
    Object.assign(notificationCentreEl.style, {
      left: `${output.rect.x}px`,
      top: `${output.rect.y}px`,
      width: `${output.rect.width}px`,
      height: `${output.rect.height}px`,
    });
  }

  const dialog = document.createElement('div');
  dialog.className = 'notification-centre-dialog';
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  dialog.setAttribute('aria-label', 'Notifications');
  /* A click inside the dialog stays inside it. The clipboard picker leaves
     this to its rows, because every row there is a button and a click that
     missed one is a click that meant to close it; a centre is mostly text, so
     the same rule would make reading a long message a way to dismiss the list
     it is in. What closes it is a click outside the dialog, which the
     document's own listener sees. */
  dialog.addEventListener('click', (e) => e.stopPropagation?.());

  const list = document.createElement('div');
  list.className = 'notification-centre-list';
  list.setAttribute('role', 'listbox');
  /* Announced as it changes, because it does so on its own: a notification
     arriving while the centre is open adds a row nobody asked for, and a
     reader that is not told about it goes on reading a list that has moved
     under it. `polite` and not `assertive` — the popup is the interruption,
     this is the record of one. */
  list.setAttribute('aria-live', 'polite');

  if (notificationHistory.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'notification-centre-empty';
    /* Two reasons for an empty list — nothing has notified, or the record is
       turned off by `notifications.history: 0` — and the shell is not told
       which, so it says the one that is true either way. */
    empty.textContent = 'No notifications.';
    list.append(empty);
  }

  for (const entry of notificationHistory) {
    list.append(notificationRow(entry));
  }
  dialog.append(list);

  const footer = document.createElement('div');
  footer.className = 'notification-centre-footer';
  const clear = document.createElement('button');
  clear.className = 'notification-centre-clear';
  clear.textContent = 'Clear all';
  keyNavRowEl(clear);
  clear.addEventListener('click', (e) => {
    e.stopPropagation?.();
    /* No id is "forget everything", the same shape `clipboard.forget` has.
       Nothing is closed by it: the senders were told when their popups went,
       and being tidied out of a list they cannot see is not their business. */
    send({ type: 'notification.forget' });
  });
  footer.append(clear);
  dialog.append(footer);

  notificationCentreEl.append(dialog);

  /* Arrows to choose, Enter for the row's default action where it has one,
     Delete to forget the row, Escape to go. A row's own action buttons are
     not stops of their own: they are a second axis, and a list where Down
     sometimes moves to the next notification and sometimes to the second
     button of this one is a list nobody can predict. Enter takes the default
     action, which is what clicking the row does. */
  bindKeyNav('notifications-centre', dialog, {
    dismiss: closeNotificationCentre,
    remove: (row) => row._keyRemove?.(),
  });

  /* Tell the compositor where the dialog is, so it draws that piece of the
     shell above the windows — see setOverlay's own comment in state.js. The
     dialog alone, not the docking box that spans the output. */
  setOverlay('notifications-centre', dialog);
}

function notificationRow(entry) {
  const row = document.createElement('div');
  row.className = 'notification-centre-row urgency-' + (entry.urgency ?? 1);
  /* Read out as one thing rather than as four fragments. The visible row is
     an application name, an age, a summary and a body in that order, which is
     the order somebody scanning wants; read aloud, the summary is the part
     that says whether the rest is worth hearing, so it comes first. */
  keyNavRowEl(row, [entry.summary, entry.body, entry.app_name,
    notificationAge(entry.at)].filter(Boolean).join(', '));
  /* What Delete does here, written on the element for the reason the
     clipboard's rows give: the list is rebuilt on every message. */
  row._keyRemove = () => send({ type: 'notification.forget', id: entry.id });

  const head = document.createElement('div');
  head.className = 'notification-centre-head';

  const app = document.createElement('span');
  app.className = 'notification-centre-app';
  app.textContent = entry.app_name || 'notification';
  head.append(app);

  const age = document.createElement('span');
  age.className = 'notification-centre-age';
  age.textContent = notificationAge(entry.at);
  head.append(age);

  const forget = document.createElement('button');
  forget.className = 'notification-centre-forget';
  forget.textContent = '✕';
  forget.addEventListener('click', (e) => {
    e.stopPropagation?.();
    send({ type: 'notification.forget', id: entry.id });
  });
  head.append(forget);
  row.append(head);

  if (entry.summary) {
    const summary = document.createElement('div');
    summary.className = 'notification-centre-summary';
    summary.textContent = entry.summary;
    row.append(summary);
  }
  if (entry.body) {
    const body = document.createElement('div');
    body.className = 'notification-centre-body';
    /* textContent, not innerHTML, for the reason showNotification gives: a
       body is text from an arbitrary program and this is a web page. The
       centre is the worse place to get this wrong, because what is in it was
       written by something that has already stopped running. */
    body.textContent = entry.body;
    row.append(body);
  }

  const actions = (entry.actions ?? []).filter((a) => a.key !== 'default');
  if (actions.length > 0) {
    const buttons = document.createElement('div');
    buttons.className = 'notification-centre-actions';
    for (const action of actions) {
      const button = document.createElement('button');
      button.textContent = action.label || action.key;
      button.addEventListener('click', (e) => {
        e.stopPropagation?.();
        /* The same message the popup sends. The application is told its
           action was invoked whether the button pressed was on a popup or on
           a row here — from the sender's side there is no difference, and the
           compositor drops an acted-on notification from the history, so the
           row goes with the next `notification.history`. */
        send({ type: 'notification.action', id: entry.id, action: action.key });
      });
      buttons.append(button);
    }
    row.append(buttons);
  }

  /* Clicking the row invokes the default action where there is one, which is
     what clicking the popup does. Where there is none the row does nothing:
     a click that silently threw the message away would be a way to lose the
     thing the centre exists to keep. */
  const fallback = (entry.actions ?? []).find((a) => a.key === 'default');
  if (fallback) {
    row.addEventListener('click', () => {
      send({ type: 'notification.action', id: entry.id, action: 'default' });
    });
    row.classList.add('notification-centre-clickable');
  }

  return row;
}

/* ------------------------------------------------------------------------
 * Notification popups
 * --------------------------------------------------------------------- */

/* How long a notification stays when the sender does not say.
 *
 * The specification lets an application pass -1 for "you decide" and 0 for
 * "never expire". Critical notifications are the case that matters: the
 * specification says they must not expire on their own, and an application
 * marking something critical has usually decided it needs an answer. */
const NOTIFICATION_TIMEOUT_MS = 5000;

/* How many popups may be on screen at once.
 *
 * A sender can make one permanent with `urgency: 2` or `timeout: 0`, and
 * nothing else bounds how many it sends, so a spamming client would grow the
 * page's heap and the shell's overlay rectangles without limit. Past this the
 * oldest goes, which is what the notification daemons do. */
const MAX_NOTIFICATION_POPUPS = 8;

/* Which output a notification belongs to — the one showing the window of the
 * app that sent it.
 *
 * The notification names its app, and the shell knows where every window of
 * that app is (an app is a wayland `app_id`, its windows are the `views` that
 * carry it). Its output is the one hosting the workspace that window is on. An
 * app with no window — a daemon, a background service, a notifier run headless
 * — has no output to claim, so the notification lands on the output being
 * looked at, which is where a fallback ought to sit. */
function notificationOutputName(message) {
  const app = String(message.app_name || '').toLowerCase();
  for (const [id, view] of views) {
    if (String(view.app_id || '').toLowerCase() !== app) continue;
    const root = hostOfWorkspace(workspaceOf(id));
    if (root) return root;
  }
  /* The app has no window on screen — a daemon, a headless notifier — so it
     claims no output; the fallback is the one being looked at. */
  return activeOutputName();
}

/* The two reasons every output is kept quiet at once: the desktop was told to
 * be quiet, or it is being recorded. Both are properties of the session, so
 * neither can be answered per screen. */
function notificationPopupsSuppressedEverywhere() {
  return notificationDndManual || screencastActive;
}

/* Whether a popup is kept off *one* output.
 *
 * A fullscreen window covers the output showing it and says nothing about the
 * others, which is the scoping every other reader of `fullscreens` uses — the
 * bar hides through `fullscreenOn(output.workspace)`, in the same breath as it
 * asks what that output is showing. Asking the map's size instead made it a
 * session-wide question, so a video taken fullscreen on the second monitor
 * silenced every notification on the first, and the same thing happened to a
 * stale entry left on a workspace nobody was looking at. */
function notificationPopupsSuppressed(output) {
  if (notificationPopupsSuppressedEverywhere()) return true;
  return output ? fullscreenOn(output.workspace) !== null : false;
}

/* Existing popups leave without becoming dismissed or expired. They remain in
 * compositor history, and lifting suppression never has anything to replay.
 *
 * Given an output, only that one's: a fullscreen window covers the corner it is
 * drawn in, and the popups on every other monitor are none of its business.
 * Answering whether anything left is what lets the layout pass call this on
 * every relayout of a covered screen without walking the rectangles for a
 * stack that was already empty. */
function suppressNotificationPopups(output = null) {
  let removed = false;
  for (const [id, entry] of notifications) {
    if (output && entry.output !== output.name) continue;
    clearTimeout(entry.timer);
    clearTimeout(entry.fallback);
    entry.el.remove();
    notifications.delete(id);
    removed = true;
  }
  if (removed) reportNotificationRect();
  return removed;
}

function setNotificationDnd(value) {
  notificationDndManual = value;
  if (notificationPopupsSuppressedEverywhere()) suppressNotificationPopups();
}

function setScreencastActive(value) {
  screencastActive = value;
  if (notificationPopupsSuppressedEverywhere()) suppressNotificationPopups();
}

function showNotification(message) {
  dropNotification(message.id, false);

  /* A notification is drawn over the output its source window is on, not over
     some global one — a message from an app sitting on the left monitor
     belongs in that monitor's corner, not the right one's. Resolved by the
     app that sent it; a notification from an app with no window (a daemon, a
     background service) falls back to the output being looked at.

     Resolved before the gate is asked, because which screen this lands on is
     what decides whether anything covers it. */
  const output = outputs.get(notificationOutputName(message))
    ?? [...outputs.values()][0];
  if (notificationPopupsSuppressed(output)) return;

  const hostEl = output?.notificationsEl;
  if (!hostEl) return; // no outputs yet; a later layout will not replay this

  /* A notification extension may keep this popup off screen. The notification
     still reaches the centre and the history — only the popup is filtered. A
     throw is contained and the popup shows, so a bad filter cannot silence the
     desktop. */
  const notifExt = typeof activeNotificationDescriptor === 'function'
    ? activeNotificationDescriptor() : null;
  if (notifExt && typeof notifExt.filter === 'function') {
    let show = true;
    try {
      show = notifExt.filter(message) !== false;
    } catch (error) {
      console.error(`notification extension filter: ${error?.message ?? error}`);
    }
    if (!show) return;
  }

  const el = document.createElement('div');
  el.className = 'notification urgency-' + (message.urgency ?? 1);

  const head = document.createElement('div');
  head.className = 'notification-head';

  const app = document.createElement('span');
  app.className = 'notification-app';
  app.textContent = message.app_name || 'notification';
  head.append(app);

  const close = document.createElement('button');
  close.className = 'notification-close';
  close.textContent = '×';
  close.addEventListener('mousedown', (event) => {
    event.stopPropagation();
    send({ type: 'notification.dismiss', id: message.id });
    dropNotification(message.id, false);
  });
  head.append(close);
  el.append(head);

  if (message.summary) {
    const summary = document.createElement('div');
    summary.className = 'notification-summary';
    summary.textContent = message.summary;
    el.append(summary);
  }
  if (message.body) {
    const body = document.createElement('div');
    body.className = 'notification-body';
    /* textContent, not innerHTML: a notification body is text from an arbitrary
       program, and the shell is a web page. Rendering it as markup would let
       any application that can send a notification run script in the desktop. */
    body.textContent = message.body;
    el.append(body);
  }

  const actions = (message.actions ?? []).filter((a) => a.key !== 'default');
  if (actions.length > 0) {
    const row = document.createElement('div');
    row.className = 'notification-actions';
    for (const action of actions) {
      const button = document.createElement('button');
      button.textContent = action.label || action.key;
      button.addEventListener('mousedown', (event) => {
        event.stopPropagation();
        send({ type: 'notification.action', id: message.id, action: action.key });
        dropNotification(message.id, false);
      });
      row.append(button);
    }
    el.append(row);
  }

  /* Clicking the body invokes the default action if there is one, which is what
     every notification daemon does and what applications expect. */
  el.addEventListener('mousedown', () => {
    const fallback = (message.actions ?? []).find((a) => a.key === 'default');
    if (fallback) {
      send({ type: 'notification.action', id: message.id, action: 'default' });
    } else {
      send({ type: 'notification.dismiss', id: message.id });
    }
    dropNotification(message.id, false);
  });

  /* A notification extension may decorate the popup the shell built — add a
     badge, recolour it, attach its own controls. It is handed the element and
     the notification; a throw leaves the default popup intact rather than
     taking the notification down with it. */
  if (notifExt && typeof notifExt.render === 'function') {
    try {
      notifExt.render({ notification: message, el });
    } catch (error) {
      console.error(`notification extension render: ${error?.message ?? error}`);
    }
  }

  hostEl.append(el);
  animateNotificationIn(el);

  const timeout = message.timeout;
  const critical = (message.urgency ?? 1) >= 2;
  const ms = timeout > 0 ? timeout
    : (timeout === 0 || critical ? 0 : NOTIFICATION_TIMEOUT_MS);

  /* The oldest goes before this one is registered: a permanent popup is a
     thing a sender can ask for, but not an unbounded number of them. */
  while (notifications.size >= MAX_NOTIFICATION_POPUPS) {
    const oldest = notifications.keys().next().value;
    if (oldest === undefined) break;
    /* The map is what the cap counts, but the element and its fallback timer
       are not bounded by it: a sender can evict faster than an exit tween
       finishes. A cap eviction removes synchronously instead. */
    dropNotification(oldest, true, true);
  }

  notifications.set(message.id, {
    el,
    output: output.name,
    timer: ms > 0
      ? setTimeout(() => dropNotification(message.id, true), ms)
      : null,
    /* Set when it is on its way out; see dropNotification. */
    fallback: null,
  });
  /* The stack grew, so where it is has changed. Reported after the entry
     is registered, because the rectangle is measured from the DOM. */
  reportNotificationRect();
}

/* Remove one from the screen. `expired` distinguishes a timer running out from
 * a user acting, because the sending application is told which happened. */
function dropNotification(id, expired, immediate = false) {
  const entry = notifications.get(id);
  if (!entry) return;

  clearTimeout(entry.timer);
  /* Dropped from the map now, kept on screen a moment longer. The map is what
     answers a second dismissal, a late expiry and a replacement arriving under
     the same id, and all three should find this notification already gone —
     but the element it names is still there being animated away, so the
     removal is what the animation is handed rather than something that has
     already happened by the time it starts. */
  notifications.delete(id);

  let removed = false;
  const remove = () => {
    if (removed) return;
    removed = true;
    clearTimeout(entry.fallback);
    entry.el.remove();
    reportNotificationRect();
  };
  /* The exit is a tween, and a tween runs on animation frames — which stop
     while the screens are off, because a client that is not being invited to
     draw is not drawing. A notification dismissed as the monitor goes to sleep
     has its removal frozen part way through, and what comes back with the
     screen is an element nothing on it accounts for: the strip still has a
     child, so the compositor is still told to draw that rectangle of shell
     over the windows, and no click and no timer will ever take it away.
     setTimeout is not on the animation clock, so this is the one that lands. */
  if (immediate) {
    /* Called for a cap eviction, where the tween must not be the thing that
       decides when the element and its timer go: 20 senders can arrive while
       one exit runs. The map key is already gone; take the element with it. */
    remove();
  } else {
    entry.fallback = setTimeout(remove, NOTIFICATION_EXIT_FALLBACK_MS);
    animateNotificationOut(entry.el, remove);
  }
  reportNotificationRect();

  if (expired) send({ type: 'notification.expire', id });
}

/* How long an exit animation is given before it is finished by hand. Well past
 * the two tweens it is made of (`--anim` twice, so under half a second), and
 * short enough that a stuck notification is a blink rather than something the
 * user has to live with. */
const NOTIFICATION_EXIT_FALLBACK_MS = 2000;

/* A monitor went away with notifications still on it.
 *
 * Their elements went with its half of the desktop, and the rectangle the
 * compositor was given for that strip is cleared by dropOverlaysForOutput —
 * but the notifications themselves are still open as far as the applications
 * that sent them are concerned, and a message does not stop mattering because
 * a screen went to sleep. So they move to a screen that is still there, timers
 * and all, rather than being thrown away.
 *
 * With no screen left there is nowhere to move them to. They end as dismissed,
 * which is what the sender is told, because the alternative is a notification
 * this shell will never draw again and never close. */
function rehomeNotifications(gone) {
  const host = [...outputs.values()][0] ?? null;

  for (const [id, entry] of notifications) {
    if (entry.output !== gone) continue;
    if (!host) {
      clearTimeout(entry.timer);
      clearTimeout(entry.fallback);
      entry.el.remove();
      notifications.delete(id);
      send({ type: 'notification.dismiss', id });
      continue;
    }
    entry.output = host.name;
    host.notificationsEl.append(entry.el);
  }
  reportNotificationRect();
}

/* Where the notifications are, so the compositor can draw them above the
   windows. One rectangle per popup rather than one around the column: the
   column has a gap between cards and no background of its own, so its
   rectangle includes the gaps — and the page's pixels there are the desktop's
   wallpaper, which the compositor would then draw in front of the window the
   column is over. That is the band of wallpaper seen between notifications.
   Nothing when a container is empty: the element is still there, and a
   rectangle of empty shell drawn over a window would be a hole in it.
   Reported per output, because a notification now lives in the corner of the
   output it came from — a single rectangle would put every one of them over
   one screen.
   One that is animating away still counts as being there: it is still a child
   of the container until removal, which is what keeps its card composited for
   the length of its own exit, and its collapse is what its rectangle follows. */
function reportNotificationRect() {
  for (const [name, output] of outputs) {
    setOverlay(`notifications:${name}`, [...output.notificationsEl.children]);
  }
}
