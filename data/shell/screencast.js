/* SPDX-License-Identifier: MIT
 *
 * The screen-share chooser, the remote-control one, and the shortcut one.
 *
 * An application asks to share the screen, the portal asks the compositor, and
 * the compositor asks the person sitting there. This draws the asking.
 *
 * Three questions through one dialog, because there is one keyboard and one
 * person and the compositor has one chooser slot. A 'screencast.pick' with a
 * 'devices' list is the RemoteDesktop portal rather than ScreenCast: the
 * application is asking to drive this machine, not only to watch it. The rows
 * and the keys are identical — it may also have asked for a picture, in which
 * case there is a list to choose from — and what changes is the sentence at
 * the top, which is the part somebody is actually agreeing to.
 *
 * It draws only. The highlight moves and the choice is made in the compositor,
 * which sends the whole list again each time — the shell is a page the
 * compositor composites and it receives no input of its own, so a chooser that
 * handled its own keys would handle none. That is the same split the overview
 * runs on: the shell decides what it looks like, the compositor decides what
 * the keyboard does.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

/* What a chooser owes a screen reader, and what it must not do.
 *
 * The compositor owns the keys while one of these is up — it intercepts every
 * press before the page sees one, which is why there is no `keydown` here and
 * no `shell.focus` (shell.md names this chooser as the exception to `keys.js`).
 * What the page does own is its own focus and what an assistive client is
 * told: that the question is a dialog, which row is the answer, and where the
 * document's focus is so a reader follows the arrows the compositor is
 * pressing. A row with only a highlight is drawn but unreachable; a dialog
 * with no role is a stray sentence over the desktop.
 *
 * Moving the document's focus does not move the desktop's: it is the page's
 * internal caret, not the Wayland keyboard, so it takes nothing from the
 * window that had it.
 */

/* Make a chooser one dialog to the accessibility tree, named by its title
 * and described by the sentence underneath it. `-1` rather than `0` because
 * it is reachable by script but not a Tab stop: there is one dialog and it
 * goes away when answered, and a Tab stop left behind is a place the caret
 * could land in an empty page. */
function markScreencastDialog(dialog, title, help) {
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  dialog.tabIndex = -1;
  title.id = 'screencast-title';
  help.id = 'screencast-help';
  dialog.setAttribute('aria-labelledby', 'screencast-title');
  dialog.setAttribute('aria-describedby', 'screencast-help');
}

/* Mark a row as one of the things being chosen between.
 *
 * `aria-selected` is the same statement as the `selected` class, said in the
 * tree a screen reader walks, and it is redrawn on every arrow because the
 * compositor re-sends the whole list rather than moving anything here. */
function markScreencastSource(row, index, selected) {
  const here = index === selected;
  if (here) row.classList.add('selected');
  row.setAttribute('role', 'option');
  row.setAttribute('aria-selected', here ? 'true' : 'false');
  /* A roving Tab stop: the list is entered once and the arrows do the rest,
     as on every other list the shell draws. */
  row.tabIndex = here ? 0 : -1;
}

/* Put the document's focus on the row the compositor has highlighted.
 *
 * Called after the dialog is in the page, because focusing a detached element
 * does nothing in a real document. A question with no rows — the remote
 * session that only wants to drive, the yes-or-no shortcut list — focuses the
 * dialog itself, which is the whole of what is being asked. */
function focusScreencastChoice(dialog, row) {
  (row ?? dialog).focus?.();
}

/* A list of words as somebody would say it: 'a', 'a and b', 'a, b and c'.
 *
 * Written out rather than joined with commas because this line is a sentence
 * the person is being asked to agree to, and 'keyboard, mouse' in the middle of
 * one reads as a fragment of a form. */
function listPhrase(words) {
  if (words.length <= 1) return words.join('');
  return `${words.slice(0, -1).join(', ')} and ${words[words.length - 1]}`;
}

/* What to call a source whose own name is empty.
 *
 * Only the two kinds that borrow a client's text can be empty: a window with
 * no title, and — in principle — a monitor with no name. The kinds that stand
 * for something the compositor decides moment to moment ('all-outputs',
 * 'follow-window', 'follow-output') arrive named, because there is nothing
 * else they could be called. */
const SCREENCAST_UNNAMED = {
  output: 'a monitor',
  window: 'an untitled window',
};

/* What the compositor last sent, so a redraw does not need it re-sent. */
let screencastPick = null;

/* Which request is on screen. An answer for one that has already been dealt
 * with must not put the chooser back up. */
let screencastPickId = 0;

function showScreencastPicker(message) {
  screencastPick = message;
  screencastPickId = message.id;
  renderScreencastPicker();
}

function hideScreencastPicker(id) {
  /* Only the one that is up. A late 'done' for an earlier request would
     otherwise take down the chooser that replaced it. */
  if (id !== undefined && id !== screencastPickId) return;
  screencastPick = null;
  screencastPickId = 0;
  renderScreencastPicker();
}

function renderScreencastPicker() {
  /* Whether this is the chooser appearing or the chooser being redrawn.
   *
   * The compositor owns the highlight and answers every arrow key by sending
   * the whole list again, so this function runs once per keypress and builds a
   * new dialog element every time. An entrance declared on the element — which
   * is what this was — therefore played again on each move down the list.
   * Asked before the rebuild, because afterwards there is nothing left to ask. */
  const wasUp = !screencastEl.hidden;

  /* replaceChildren rather than clearing textContent: the second draws over
     the first only if the first is really gone, and a chooser that stacked
     would keep the old highlight visible under the new one. */
  screencastEl.replaceChildren();
  if (!screencastPick) {
    screencastEl.hidden = true;
    /* Nothing above the windows any more. Without this the compositor keeps
       drawing the piece of the shell the chooser was in, over whatever is
       there now. */
    reportScreencastRect(null);
    return;
  }
  screencastEl.hidden = false;

  /* Over the monitor being looked at, rather than centred across all of them:
     the shell is one page spanning the whole layout, so a dialog centred in it
     lands in the middle of the desk — between two monitors, on the usual
     two-monitor desk. */
  dockToOutput(screencastEl);

  const dialog = document.createElement('div');
  dialog.className = 'screencast-dialog';

  /* What is being asked for. An empty list — or a compositor too old to send
     one — is the screen share this dialog has always been. */
  const devices = Array.isArray(screencastPick.devices)
    ? screencastPick.devices
    : [];
  const remote = devices.length > 0;
  const inputCapture = screencastPick.purpose === 'input-capture';
  /* A remote request that wants only the pointer is one thing, and it is the
     shape an X client's emulated input takes — a controller driving the
     desktop, xdotool, a game recentering its aim. "Control this computer"
     would be describing something larger than the grant, and the grant is
     what the person is agreeing to. */
  const cursorOnly = remote && devices.length === 1 && devices[0] === 'mouse';

  const title = document.createElement('div');
  title.className = 'screencast-title';
  title.textContent = inputCapture
    ? 'Let an application capture your input'
    : cursorOnly
    ? 'Let an application control the cursor'
    : remote
    ? 'Let an application control this computer'
    : 'Share your screen';
  dialog.append(title);

  const help = document.createElement('div');
  help.className = 'screencast-help';
  help.textContent = inputCapture
    ? 'Local keyboard and pointer events would be sent to the application after you cross one of its screen-edge barriers.'
    : cursorOnly
    ? 'An application is asking to move and click the pointer on this desktop.'
    : remote
    ? 'An application is asking to use this desktop as if it were sitting here.'
    : 'An application is asking for a picture of this desktop.';
  dialog.append(help);
  markScreencastDialog(dialog, title, help);

  /* The device set, spelled out and marked as the warning it is.
   *
   * Separate from the help line rather than folded into it because it is the
   * specific thing being agreed to and the one part that varies between one
   * request and the next: a session that only wants the mouse is a different
   * decision from one that wants the keyboard too. The compositor sends the
   * words already in a fixed order, so this joins rather than sorts. */
  if (remote) {
    const grant = document.createElement('div');
    grant.className = 'screencast-devices';
    grant.textContent = inputCapture
      ? `It would receive events from the ${listPhrase(devices)}. Press Ctrl+Alt+Escape to stop capture.`
      : `It would be able to use the ${listPhrase(devices)}.`;
    dialog.append(grant);
  }

  const list = document.createElement('div');
  list.className = 'screencast-list';
  list.setAttribute('role', 'listbox');
  list.setAttribute('aria-label', 'What to share');

  const sources = Array.isArray(screencastPick.sources)
    ? screencastPick.sources
    : [];
  /* A remote session that also asked for a picture has rows to choose between,
     and without a word here the list reads as a second, unrelated question.
     One that did not has no rows at all, and the dialog is a plain yes or no. */
  if (remote && sources.length > 0) {
    const heading = document.createElement('div');
    heading.className = 'screencast-help';
    heading.textContent = 'It would also see:';
    dialog.append(heading);
  }
  sources.forEach((source, index) => {
    const row = document.createElement('div');
    row.className = 'screencast-source';
    /* The highlight the compositor is holding, said as a class for the eye
       and as `aria-selected` for the tree a screen reader walks. */
    markScreencastSource(row, index, screencastPick.selected);
    row.dataset.kind = source.kind;

    const label = document.createElement('div');
    label.className = 'screencast-label';
    /* A window with no title is still a window, and a row with no text in it
       looks like a bug rather than a choice.
       The compositor always names the three kinds that point at nothing in
       particular — there is no title to fall back from — so only the two that
       carry a client's own text need standing in for. */
    label.textContent = source.label
      || SCREENCAST_UNNAMED[source.kind]
      || 'something to share';
    row.append(label);

    if (source.detail) {
      const detail = document.createElement('div');
      detail.className = 'screencast-detail';
      detail.textContent = source.detail;
      row.append(detail);
    }
    list.append(row);
  });
  dialog.append(list);

  const keys = document.createElement('div');
  keys.className = 'screencast-keys';
  /* The verb has to match what Enter does. 'Enter share' over a dialog that
     hands somebody the keyboard would be describing the wrong consent, and a
     list with no rows in it has nothing to choose between. */
  keys.textContent = [
    sources.length > 1 ? '↑↓ choose' : null,
    remote ? 'Enter allow' : 'Enter share',
    'Esc cancel',
  ]
    .filter(Boolean)
    .join(' · ');
  dialog.append(keys);

  screencastEl.append(dialog);
  if (!wasUp) animateScreencastIn(dialog, [...list.children]);

  /* Keep the highlight in view. The list of windows is as long as the desktop
     is busy, and the one that is highlighted is the only row that matters. */
  const selected = list.querySelector('.selected');
  if (selected && selected.scrollIntoView) {
    selected.scrollIntoView({ block: 'nearest' });
  }

  /* The page's own focus goes where the compositor's highlight is, after the
     append so the element is really in the document. This is what a screen
     reader follows when an arrow key moves the highlight: the compositor
     re-sends the list, the old row is destroyed, and without this the focus
     falls back to the page body and the selection is only a colour. */
  focusScreencastChoice(dialog, selected);

  reportScreencastRect(dialog);
}

/* The third question: keys an application wants to hear without having focus.
 *
 * 'shortcuts.pick' rather than a third shape of 'screencast.pick' because it
 * is not about what may be watched or driven — it is about which chords stop
 * belonging to whatever has focus, for as long as that application runs. There
 * is nothing to choose between, so there is no highlight and no ↑↓: the answer
 * is yes or no to the whole list, and the compositor routes Enter and Esc here
 * exactly as it does for the other two. */
let shortcutsPick = null;
let shortcutsPickId = 0;

function showShortcutsPicker(message) {
  shortcutsPick = message;
  shortcutsPickId = message.id;
  renderShortcutsPicker();
}

function hideShortcutsPicker(id) {
  if (id !== undefined && id !== shortcutsPickId) return;
  shortcutsPick = null;
  shortcutsPickId = 0;
  renderShortcutsPicker();
}

/* The same element the other two use, because the compositor has one chooser
 * slot and cannot have two of these up at once. Sharing it is also what keeps
 * the overlay bookkeeping honest: one dialog, one rectangle reported, one
 * piece of the shell drawn above the windows. */
function renderShortcutsPicker() {
  const wasUp = !screencastEl.hidden;
  screencastEl.replaceChildren();
  if (!shortcutsPick) {
    screencastEl.hidden = true;
    reportScreencastRect(null);
    return;
  }
  screencastEl.hidden = false;

  dockToOutput(screencastEl);

  const dialog = document.createElement('div');
  dialog.className = 'screencast-dialog';

  const title = document.createElement('div');
  title.className = 'screencast-title';
  title.textContent = 'Give an application a keyboard shortcut';
  dialog.append(title);

  const help = document.createElement('div');
  help.className = 'screencast-help';
  /* Named where the frontend could name it. An application it could not
     identify is worth saying out loud rather than leaving the sentence to read
     as though nothing were asking. */
  const app = shortcutsPick.app || 'An unidentified application';
  help.textContent =
    `${app} is asking to be told when these keys are pressed, `
    + 'even while you are working in another window.';
  dialog.append(help);
  /* The same dialog to a screen reader, and the one difference the question
     has: there is nothing to choose between, so the list below is a plain
     list and the focus goes on the question rather than on a row. */
  markScreencastDialog(dialog, title, help);

  const list = document.createElement('div');
  list.className = 'screencast-list';
  list.setAttribute('role', 'list');
  list.setAttribute('aria-label', 'Shortcuts it would hear');
  const shortcuts = Array.isArray(shortcutsPick.shortcuts)
    ? shortcutsPick.shortcuts
    : [];
  shortcuts.forEach((shortcut) => {
    const row = document.createElement('div');
    /* No 'selected' on any of them: nothing here is being chosen between, and
       a highlight would say otherwise. So no `aria-selected` either: a screen
       reader that heard one would offer a choice that does not exist. */
    row.className = 'screencast-source';
    row.setAttribute('role', 'listitem');
    row.dataset.kind = 'shortcut';

    const label = document.createElement('div');
    label.className = 'screencast-label';
    label.textContent = shortcut.trigger || 'an unspelled chord';
    row.append(label);

    const detail = document.createElement('div');
    detail.className = 'screencast-detail';
    /* An application that declines to say what a key is for is worth seeing as
       exactly that, rather than as a blank line. */
    detail.textContent = shortcut.description || 'no reason given';
    row.append(detail);

    list.append(row);
  });
  dialog.append(list);

  const keys = document.createElement('div');
  keys.className = 'screencast-keys';
  keys.textContent = 'Enter allow · Esc cancel';
  dialog.append(keys);

  screencastEl.append(dialog);
  if (!wasUp) animateScreencastIn(dialog, [...list.children]);
  /* The question has no row to stand on, so it is the dialog that holds the
     page's focus: Enter allows the whole list and Escape refuses it, and both
     of those are said in the line under it. */
  focusScreencastChoice(dialog);
  reportScreencastRect(dialog);
}

/* Tell the compositor where the dialog is, so it can draw that piece of the
 * shell above the windows.
 *
 * The shell is one buffer underneath the whole desktop — every window is
 * painted into a hole in it — so a dialog it draws is behind them by
 * construction. Naming the rectangle is what lets the compositor draw the
 * same buffer a second time, cropped to this, on top. The dialog alone rather
 * than the whole screen: what is being chosen between is the windows, and
 * covering them to ask about them would be a strange way to ask. */
function reportScreencastRect(dialog) {
  /* One of several things that can float now, so it goes through the shared
     list rather than owning the compositor's single slot. */
  setOverlay('screencast', dialog);
}

/* The not-responding dialog (misc.enable_anr_dialog). The compositor pings
 * each window and sends view.anr when one goes quiet; this asks whether to
 * wait or force quit, and view.anr_resolve carries the answer back. The card
 * reuses the chooser's styling — it is the same kind of question, asked over
 * the windows rather than in the bar. */
let anrId = 0;
/* Simultaneous ANRs, first come first shown.
 *
 * Two clients can go quiet in the same ping round and the compositor sends
 * both at once. Showing the second over the first would drop the first
 * question entirely: its id is replaced, its late resolve is ignored as
 * stale, and it is silently auto-waited when its grace runs out without ever
 * having been asked about. So a dialog that arrives while one is up waits
 * here, and is shown when the one ahead of it is answered. A queued window
 * whose own grace expires underneath — or which pongs, or goes away — is
 * dropped from the queue by the same hideAnrDialog the open one answers to,
 * so nobody is asked about a window that is responding again or gone. */
const anrQueue = [];

function showAnrDialog(message) {
  if (anrId !== 0) {
    anrQueue.push(message);
    return;
  }
  anrId = message.id;
  dockToOutput(anrEl);
  anrEl.hidden = false;
  anrEl.replaceChildren();

  const dialog = document.createElement('div');
  dialog.className = 'screencast-dialog';
  /* The compositor owns the screen-share chooser's keys, but this dialog is
     the shell's own question and its rows are click-only divs — so it takes
     the keyboard like every other picker here, with arrows and Enter over
     its two rows and the first one lit. Wait is the safe answer and therefore
     the first one: the selection opens where doing nothing would land. */
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  dialog.setAttribute('aria-label', 'Window not responding');
  keyNavOpen('anr');

  const title = document.createElement('div');
  title.className = 'screencast-title';
  title.textContent = 'Window not responding';
  dialog.append(title);

  const help = document.createElement('div');
  help.className = 'screencast-help';
  const name = message.title || message.app_id || 'A window';
  help.textContent = `${name} has stopped responding. Wait for it to catch up, or force it closed.`;
  dialog.append(help);

  const list = document.createElement('div');
  list.className = 'screencast-list';
  for (const [action, label] of [['wait', 'Wait'], ['quit', 'Force Quit']]) {
    const row = document.createElement('div');
    row.className = 'screencast-source';
    keyNavRowEl(row, label);
    const labelEl = document.createElement('div');
    labelEl.className = 'screencast-label';
    labelEl.textContent = label;
    row.append(labelEl);
    row.addEventListener('click', () => {
      send({ type: 'view.anr_resolve', id: anrId, action });
      hideAnrDialog(anrId);
    });
    list.append(row);
  }
  dialog.append(list);

  anrEl.append(dialog);
  /* Escape is Wait: it is the answer doing nothing gives, and the only way
     out of this dialog that does not force-quit a program somebody may only
     have paused. */
  bindKeyNav('anr', dialog, {
    dismiss: () => {
      send({ type: 'view.anr_resolve', id: anrId, action: 'wait' });
      hideAnrDialog(anrId);
    },
  });
  setOverlay('anr', dialog);
}

function hideAnrDialog(id) {
  /* Only the one that is up: a late resolve for an earlier window must not
     take down the dialog of the one that replaced it. One that is merely
     queued is dropped from the queue instead — it was answered (or went
     away) before it was ever shown, and the dialog that is up is not
     answering for it. */
  if (id !== undefined && id !== anrId) {
    const queued = anrQueue.findIndex((message) => message.id === id);
    if (queued !== -1) anrQueue.splice(queued, 1);
    return;
  }
  const next = id === undefined ? null : anrQueue.shift() ?? null;
  anrId = 0;
  anrEl.hidden = true;
  anrEl.replaceChildren();
  setOverlay('anr', null);
  keyNavClose('anr');
  /* The next question takes the dialog straight away: re-showing through
     showAnrDialog reopens the keyboard with the restore window this one
     took still recorded, so the keyboard comes back once, at the end of
     the queue, rather than between questions nobody asked for. */
  if (next) showAnrDialog(next);
}
