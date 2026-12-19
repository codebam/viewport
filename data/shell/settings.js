/* SPDX-License-Identifier: MIT
 *
 * The settings panel: the desktop's own way to change how it looks.
 *
 * `docs/configuration.md` opens by justifying two tiers of configuration with
 * "a settings UI cannot run on a display that is not working", and then names
 * a settings panel twice more as the thing the runtime setters exist for.
 * Nobody had written it. This is it.
 *
 * Three things are worth knowing before changing anything here.
 *
 * **Every change applies immediately and nothing is written to disk until
 * Save.** That is the runtime tier working as designed — `config.gaps`,
 * `config.border`, `config.wallpaper` and `config.dark_mode` change the
 * compositor's copy of the config and re-announce it, without touching the
 * file — and it is what makes this a panel rather than a form. You drag a
 * number and the desktop is already that shape; you decide you preferred it
 * before and you close the panel without saving. `config.save` writes the ones
 * you kept into `settings.json` beside the config file, which is applied over
 * the config file at the next start. See `crates/viewport/src/settings.rs` for
 * why that file and not the config file itself.
 *
 * **The panel draws no state of its own.** Every value on it is read out of
 * the last `config` event and the last `output.layout`, and a change is drawn
 * only once the compositor has echoed it back. A panel that drew what it had
 * just sent would show a value the compositor refused — a negative gap, a
 * wallpaper that is not there — as though it had been applied. What it does
 * draw is its own refusal: a value the panel will not send stays in the box it
 * was typed into, with the reason beside it and Save turned off, because the
 * one thing worse than the old number coming back is the old number coming
 * back without a word. See `settingsNumber` and `settingsWallpaper`.
 *
 * **A display change is provisional.** A mode the panel will drive but the
 * display will not, a scale that puts this very dialog off the edge, a
 * rotation on the wrong screen: each of those ends with somebody looking at a
 * rectangle they can no longer read the undo button on. So the compositor
 * arms a revert on every display change and takes it back unless it is told
 * somebody can see it — see `arm_output_revert` in `state.rs`. This draws the
 * asking half: a bar across the dialog with Keep and Revert on it, which send
 * `output.confirm` and `output.revert`. Doing nothing is the same as Revert,
 * which is the property the whole arrangement is for.
 *
 * It is a dialog rather than a dropdown anchored to a bar item, unlike the
 * network picker and the power menu. Those two are lists of one kind of thing
 * and fit under the widget that opens them; this is five sections, one of
 * which is a row per monitor with a mode list in it, and a dropdown that tall
 * is a dialog wearing a hat. The box-and-dialog shape is the launcher's, for
 * the same reason the launcher uses it — the box is sized to the output being
 * looked at so the dialog lands on that monitor rather than in the middle of
 * a multi-monitor canvas.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

/* The scales worth offering as buttons.
 *
 * A fixed list rather than a free number: fractional scaling is a thing people
 * want at four or five values and a text field for it is a way to type 0.03 by
 * accident. Anything else is still reachable — `viewport msg -t
 * output.configure --name DP-1 --scale 1.1` — which is the right home for the
 * value nobody but you wants. */
const SETTINGS_SCALES = [1, 1.25, 1.5, 1.75, 2];

/* The ceiling a whole-pixel field is held to: `config.gaps` and
 * `config.border` are both validated against `0..=1 << 20` in the compositor
 * (`crates/viewport/src/apply/config.rs`), and it is the same number
 * `MAX_INBOUND_PX` snaps inbound lengths to. A tighter bound here is not a
 * safety net, it is a disagreement: a gap of 4000 set from the config file or
 * the CLI is applied and drawn, then refused by the box as soon as somebody
 * commits that box back — and a refused box turns Save off for the whole
 * panel. The panel refuses exactly what the compositor refuses, no more. */
const SETTINGS_MAX_PX = 1 << 20;

/* Derive a conservative UI scale from EDID and the mode actually being used.
 * Bad EDID is common, so no recommendation is safer than a precise-looking
 * answer from a zero, wildly implausible, or internally inconsistent size. */
function recommendedOutputScale(info) {
  const widthMm = Number(info?.physical_width_mm);
  const heightMm = Number(info?.physical_height_mm);
  const mode = Array.isArray(info?.modes)
    ? info.modes.find((candidate) => candidate.current) : null;
  if (!mode || widthMm < 40 || heightMm < 40 ||
      widthMm > 3000 || heightMm > 3000 ||
      mode.width <= 0 || mode.height <= 0) return null;

  const dpiX = mode.width * 25.4 / widthMm;
  const dpiY = mode.height * 25.4 / heightMm;
  if (!Number.isFinite(dpiX) || !Number.isFinite(dpiY) ||
      dpiX < 40 || dpiY < 40 || dpiX > 1000 || dpiY > 1000 ||
      Math.max(dpiX, dpiY) / Math.min(dpiX, dpiY) > 1.25) return null;

  const rounded = Math.round((Math.sqrt(dpiX * dpiY) / 96) * 4) / 4;
  return Math.max(SETTINGS_SCALES[0],
    Math.min(SETTINGS_SCALES[SETTINGS_SCALES.length - 1], rounded));
}

/* Build position-only requests in the order outputs are published. Width and
 * height are already logical and transformed in output.layout. */
function settingsArrangementRequests(direction) {
  let offset = 0;
  const requests = [];
  for (const [name, output] of outputs) {
    const horizontal = direction === 'horizontal';
    requests.push({
      type: 'output.configure', name,
      x: horizontal ? offset : 0,
      y: horizontal ? 0 : offset,
    });
    offset += horizontal ? output.rect.width : output.rect.height;
  }
  return requests;
}

/* The rotations, spelled exactly as `Transform`'s wire names in
 * `crates/viewport-ipc/src/geometry.rs`. That comment says these strings are
 * load-bearing and that the shell's monitor settings compare against them
 * literally; this is the code it means. The four flipped ones are left out of
 * the panel — a mirrored monitor is a thing two people a year want and a thing
 * everybody else clicks by accident — and stay reachable over the socket. */
const SETTINGS_TRANSFORMS = [
  ['normal', 'Normal'],
  ['90', '90°'],
  ['180', '180°'],
  ['270', '270°'],
];

/* The handle for the timer that retires the confirming question — see
 * settingsPending below. Declared here beside the constants rather than in
 * state.js beside settingsConfirming, because it belongs to the panel's own
 * machinery and state.js must not grow a settings-only binding; `null` when
 * no question is outstanding. */
let settingsConfirmTimer = null;

/* The boxes holding a value the panel will not send.
 *
 * A Set of the inputs themselves rather than of field names, because
 * `renderSettings` rebuilds the whole dialog from every `config` and
 * `output.layout` — a name would describe a box that no longer exists — and
 * the thing that has to be marked is the box in front of somebody. What it is
 * for is the Save button: writing a value the panel refused to apply is a
 * settings file that disagrees with the screen.
 *
 * Emptied whenever the dialog is rebuilt, because what it is rebuilt from is
 * what the compositor said, and every one of those values was accepted. */
let settingsInvalidInputs = new Set();

function toggleSettings() {
  if (settingsOpen) {
    closeSettings();
    return;
  }
  settingsOpen = true;
  /* The other dialogs go, the way a menu does: two dialogs over the same
     windows is two answers to one question, and this one is drawn where the
     launcher and the notification centre are drawn. */
  closeClipboard();
  closeLauncher();
  closeNotificationCentre();
  closeNetworkPicker();
  closeBluetoothPicker();
  closePowerPicker();
  closeCalendar();
  closeTrayMenu();
  /* Remembered before the keyboard is taken, because taking it is what loses
     it: the compositor answers shell.focus with a view.focused naming nothing,
     which sets focusedId to null on the way through. The wallpaper field is a
     real text box and the number fields are real number boxes, and none of
     them can be typed into while a window holds the keyboard. */
  settingsRestoreId = focusedId;
  send({ type: 'shell.focus' });
  /* The monitors as they are now, rather than as they were when the last
     window moved. `output.layout` carries the mode list, the scale and the
     rotation, and the shell keeps whatever arrived last — but a panel opened
     an hour into a session should not be describing an hour-old display. */
  send({ type: 'output.query' });
  renderSettings();
}

function closeSettings() {
  if (!settingsOpen) return;
  settingsOpen = false;
  /* An unanswered display change is left unanswered rather than confirmed:
     the compositor's deadline is still running and will put the monitors
     back, which is the safe half of the two — closing the panel is not
     somebody saying they can see the screen.
     The question is NOT retired with the panel, though. The compositor's
     timer is still running whether the panel is drawn or not, so the
     mirror (`settingsPending`'s 13 s) keeps running too, and reopening
     inside the window finds the Keep bar and the blocked Save where they
     were left. Clearing either here would re-enable Save with no bar to
     answer, and `config.save` silently skips the unconfirmed head
     (`head_is_unconfirmed` in `apply/config.rs`) while the footer claims
     Saved — the one lie this panel must never tell. If the mirror lapses
     while the panel is closed its callback clears the flag without
     rendering (see `settingsPending`), so a later reopen never resurrects
     a stale bar. */
  settingsSaved = null;
  settingsSaveError = null;
  settingsEl.replaceChildren();
  settingsEl.hidden = true;
  setOverlay('settings', null);
  /* Give the keyboard back to whatever had it, for the reason the launcher's
     close does: a dialog that quietly kept the keyboard would leave the next
     keystroke going nowhere, and the window that was being worked in looks
     focused while receiving nothing. A window that closed in the meantime is
     not chased — the compositor refuses a view.focus for an id that is gone. */
  if (settingsRestoreId !== null && views.has(settingsRestoreId)) {
    send({ type: 'view.focus', id: settingsRestoreId });
  }
  settingsRestoreId = null;
}

/* A display change went out, so the panel has to ask whether it worked.
 *
 * Set here rather than inferred from the next `output.layout`, because the
 * layout that comes back from a change that *did* apply and the one that comes
 * back from a change that was refused look the same from here — the refusal is
 * an `error`, and by then the question is already the right one to ask. */
function settingsPending() {
  /* The UI mirror of the compositor's 12 s revert window
     (`OUTPUT_REVERT_AFTER` in state.rs). The deadline is the compositor's to
     enforce — its timer is authoritative and this one only retires the
     question, so it is deliberately a touch longer: if the compositor has
     anything to say about it, it says it first. When no answer arrived the
     change was either reverted by the deadline or refused at the socket
     (turning off the last output, say), both of which leave no layout event
     to redraw on; without this the Keep bar and the disabled Save would
     survive the decision they were waiting for, asking about a change that
     is already settled. */
  settingsClearConfirmTimer();
  settingsConfirming = true;
  settingsConfirmTimer = setTimeout(() => {
    settingsConfirmTimer = null;
    settingsConfirming = false;
    if (settingsOpen) renderSettings();
  }, 13000);
  renderSettings();
}

function settingsClearConfirmTimer() {
  if (settingsConfirmTimer !== null) {
    clearTimeout(settingsConfirmTimer);
    settingsConfirmTimer = null;
  }
}

/* Whether Save has to stay off: a display change still unanswered, or a field
 * holding a value the panel has refused to send. */
function settingsSaveBlocked() {
  return settingsConfirming || settingsInvalidInputs.size > 0;
}

function settingsSaveTitle() {
  if (settingsConfirming) return 'Answer the display question before saving';
  if (settingsInvalidInputs.size > 0) {
    return 'Fix the settings the panel has refused before saving';
  }
  return 'Write these settings down so they survive a restart';
}

/* Redraw the Save button on its own.
 *
 * A field is being typed into when this runs and `renderSettings` replaces
 * every box it draws, so rebuilding the dialog to grey one button would take
 * the caret out from under the person who is typing. The button is looked up
 * rather than kept in a binding for the same reason: a reference taken at
 * draw time goes stale on the next redraw. */
function settingsRefreshSave() {
  const save = settingsEl.querySelector('.settings-save');
  if (!save) return;
  save.disabled = settingsSaveBlocked();
  save.title = settingsSaveTitle();
}

/* The line a refused value is explained on. Created with the box and attached
 * only while it has something to say, so a panel nobody is arguing with
 * carries no empty elements. */
function settingsNotice() {
  const notice = document.createElement('span');
  notice.className = 'settings-invalid';
  return notice;
}

/* Put the refusal under the row it belongs to.
 *
 * Not beside the box, in the row's value cell: that cell is `flex: none` and
 * right-aligned, so a long reason — the wallpaper one is most of a sentence —
 * runs off the dialog's edge and is clipped by its `overflow: hidden`. A line
 * of its own under the row has the width of the section and wraps. */
function settingsPlaceNotice(input, notice) {
  const cell = input.parentElement;
  const row = cell?.parentElement;
  if (row?.parentElement) {
    row.parentElement.insertBefore(notice, row.nextSibling);
  } else if (cell) {
    cell.append(notice);
  }
}

/* Say why a box is holding something that will not be sent, or take the line
 * away once it is not.
 *
 * The message sits under the row the box is in, which is where the eye already
 * is, and it is the refusal: nothing goes out on the socket while it is
 * showing. Escape puts the last applied value back and this takes the line
 * away with it — see settingsNumber and settingsWallpaper. */
function settingsMarkInvalid(input, notice, problem) {
  if (problem === null) {
    settingsInvalidInputs.delete(input);
    input.removeAttribute('aria-invalid');
    notice.remove();
  } else {
    settingsInvalidInputs.add(input);
    input.setAttribute('aria-invalid', 'true');
    notice.textContent = problem;
    if (!notice.parentElement) settingsPlaceNotice(input, notice);
  }
  settingsRefreshSave();
}

/* Why a gap or a radius is not a number the panel will send, or null when it
 * is.
 *
 * The bounds are the ones the box declares and the compositor enforces: a
 * negative gap comes back as an `error` over a value the panel had already
 * drawn, and the ceiling is the compositor's own (`SETTINGS_MAX_PX`) rather
 * than a smaller number of the panel's own choosing. A gap or a radius that
 * high is nonsense on screen, but it is nonsense the compositor applies, so a
 * tighter bound here would refuse a value the desktop is already running and
 * turn Save off for every other setting with it. Saying which bound was
 * missed is the whole point of refusing here rather than quietly putting the
 * old number back. */
function settingsWholeNumberIssue(text) {
  const trimmed = String(text ?? '').trim();
  if (trimmed === '') return 'Enter a whole number of pixels.';
  /* Whole digits and nothing else: `12.5` is a real thing a browser's number
     box will let somebody type, and reading it as 12 is the silent clamp this
     whole path exists to stop. A sign is kept in the pattern so a negative
     number can be told from a word. */
  if (!/^-?\d+$/.test(trimmed)) return 'Enter a whole number of pixels.';
  const n = Number(trimmed);
  if (!Number.isFinite(n)) return 'Enter a whole number of pixels.';
  if (n < 0) return 'Cannot be negative.';
  if (n > SETTINGS_MAX_PX) return `Cannot be more than ${SETTINGS_MAX_PX}.`;
  return null;
}

/* Whether a wallpaper is a CSS value rather than a picture to go and find —
 * the compositor's own test (`looks_like_css` in
 * `crates/viewport/src/config.rs`), ported rather than approximated.
 *
 * Three shapes: `#…`, the keyword `transparent`, and `name(…)` where the name
 * is made of ASCII letters, digits, `-` and `_` and the value ends in `)`.
 * The arguments are not looked at: nested calls, commas and spaces are all
 * the compositor's business once the name says a constructor. It is the name,
 * and only the name, that keeps `/home/me/holiday (1)` a path. */
function settingsLooksLikeCss(value) {
  if (value.startsWith('#') || value.toLowerCase() === 'transparent') {
    return true;
  }
  if (!value.endsWith(')')) return false;
  const open = value.indexOf('(');
  if (open === -1) return false;
  const name = value.slice(0, open);
  return name !== '' && /^[A-Za-z0-9_-]+$/.test(name);
}

/* Why a wallpaper is not one the compositor can be given, or null.
 *
 * The shapes are the compositor's own (`looks_like_css` and `wallpaper_value`
 * in `crates/viewport/src/config.rs`): a CSS colour — `#rrggbb`,
 * `transparent`, or anything written `name(...)`, which covers `rgb()`, every
 * `gradient()` and `url()` itself — a URL, or a path. The empty string is a
 * real value and means "no wallpaper", so it is never refused.
 *
 * A bare word is refused rather than guessed at, which is the compositor's
 * reading too: `black` is not a colour it accepts and it could equally be a
 * relative path, and there is no telling the two apart. A value with
 * whitespace in it is a path — `holiday (1).png` is a file somebody has.
 *
 * The CSS half of this is `settingsLooksLikeCss` above, and it has to stay
 * the compositor's test rather than a reading of it: a narrower one refuses
 * a nested or vendor-prefixed gradient the desktop is already running and
 * turns Save off for the whole panel under a message about colour names. */
function settingsWallpaperIssue(text) {
  const value = String(text ?? '').trim();
  if (value === '') return null;
  if (settingsLooksLikeCss(value)) return null;
  if (value.includes('://')) return null;
  if (value.startsWith('~') || value.includes('/') || value.includes('.')) {
    return null;
  }
  if (/\s/.test(value)) return null;
  return 'A colour has to be written as #rrggbb or rgb(…), not by name.';
}

/* The compositor said something changed. Redraw if anybody is looking.
 *
 * Called for `config`, and for an `output.layout` only when the physical
 * outputs or their modes actually changed (commands.js compares a signature),
 * because the panel is drawn from those two and neither is the panel's own
 * doing: a config file reloaded from an editor, a monitor unplugged, another
 * client changing the wallpaper — all of them have to reach the switches. A
 * layer surface merely arriving announces the same heads and must not reach
 * this, so an open panel keeps its scroll, focus and half-typed field.
 * The whole dialog is rebuilt rather than diffed, which is what every other
 * picker in this shell does and is the right trade at this size. The one cost
 * worth knowing: a message arriving while the caret is in the wallpaper field
 * replaces that field, so half a typed path is lost. These messages arrive
 * when something changes rather than on a timer, and the only thing that
 * changes while somebody is typing into this panel is something else on the
 * socket — a wallpaper cycler, an editor saving the config file — so the trade
 * is a lost half-line in a case that is rare against a diffing pass in a case
 * that is not. */
function settingsChanged() {
  if (settingsOpen) renderSettings();
}

/* The compositor wrote the settings down, and said where. */
function settingsWasSaved(path) {
  settingsSaved = typeof path === 'string' ? path : '';
  settingsSaveError = null;
  if (settingsOpen) renderSettings();
}

/* The compositor refused something the panel asked for. Its `error` carries
 * the reason and the context of the request, and this is where both belong:
 * the line along the bottom of the panel, which until now could only say where
 * a successful save went.
 *
 * The context decides what the line says happened. A refused `config.save`
 * was not written down; a refused `output.configure` or `config.wallpaper`
 * was not applied, and drawing that as "not saved" would blame the overlay
 * file for a monitor that never changed. The old code drew neither, so a
 * refused rotation looked applied until the panel's 13 s mirror retired the
 * Keep bar, and a refused Arrange left half the desk moved with no word. */
function settingsRefused(context, message) {
  const request = typeof context === 'string' ? context : '';
  /* A refused `output.configure` armed no revert in the compositor, so
     there is nothing left to confirm: retire the Keep question the panel
     raised when it sent the change, and stop its mirror with it. Without
     this the bar and the blocked Save would outlive the refusal until the
     13 s mirror lapsed — and now that `closeSettings` preserves an
     outstanding question across a close, that stale bar would follow the
     panel into its next opening and block a Save that has nothing to wait
     for. A `config.wallpaper` refusal never raised the bar, and a
     `config.save` refusal must not retire a question it did not settle. */
  if (request === 'output.configure') {
    settingsClearConfirmTimer();
    settingsConfirming = false;
  }
  settingsSaveError = {
    context: request,
    message: typeof message === 'string' && message !== ''
      ? message
      : (request === 'config.save'
        ? 'The compositor could not write the settings.'
        : 'The compositor refused the change.'),
  };
  if (settingsOpen) renderSettings();
}

/* ------------------------------------------------------------------------
 * Drawing it
 * --------------------------------------------------------------------- */

function renderSettings() {
  settingsEl.replaceChildren();
  settingsEl.hidden = false;
  /* Nothing in the panel is invalid any more: it is being rebuilt from what
     the compositor last said, and every one of those values was accepted.
     Clearing here rather than in each field keeps a dialog that was rebuilt
     under a half-typed bad number from coming back with Save still dead. */
  settingsInvalidInputs.clear();

  /* Over the output being looked at, rather than centred across all of them —
     see renderClipboard's own comment for why 50%/50% is the wrong centre on a
     multi-monitor desk. `#settings` is only the docking box; the dialog inside
     it is what the box's flex centring puts in the middle of that box. */
  dockToOutput(settingsEl);

  const dialog = document.createElement('div');
  dialog.className = 'settings-dialog';
  /* A click inside the dialog must not reach the document listener that closes
     every picker: the fields are clicked for the caret and the buttons are
     clicked to act, and neither is a click that missed. */
  dialog.addEventListener('click', (e) => e.stopPropagation?.());

  dialog.append(settingsHeader());

  const body = document.createElement('div');
  body.className = 'settings-body';
  body.append(
    ...[
      settingsAppearance(),
      settingsWallpaper(),
      settingsWallpaperExtension(),
      settingsWidgetExtensions(),
      settingsGaps(),
      settingsBorder(),
      settingsDisplays(),
    ].filter(Boolean),
  );
  dialog.append(body);

  if (settingsConfirming) dialog.append(settingsConfirmBar());
  dialog.append(settingsFooter());

  settingsEl.append(dialog);

  /* While a display change is unanswered its Keep/Revert bar is the first
     question on the panel, and the keyboard lands on Keep: reaching the
     panel's first switch first would leave the one control with a deadline
     behind forty rows of toggles. Otherwise the dialog itself takes the
     caret — it is not a stop on the Tab order (-1) but it is where a press
     has to land for the panel's own keys to arrive, and Tab is trapped
     inside below so the walk wraps instead of leaving.

     The bar's buttons carry `settings-confirm-button` of their own for this
     lookup rather than the shared `.settings-button`: `querySelector` answers
     in document order, and the panel's `Use N×` recommendation button is
     built into the body, which is appended above the bar — so asking for the
     shared class would hand the caret to that button and Enter would apply
     another provisional change instead of answering the question on screen. */
  dialog.tabIndex = -1;
  const keepButton = settingsConfirming
    ? dialog.querySelector?.('.settings-confirm-button')
    : null;
  if (keepButton) keepButton.focus?.();
  else dialog.focus?.();
  dialog.addEventListener('keydown', (e) => {
    if (e.key !== 'Tab') return;
    e.preventDefault?.();
    const stops = [];
    const walk = (el) => {
      for (const child of el.children ?? []) {
        if (child.hidden) continue;
        const tag = String(child.tagName ?? '').toLowerCase();
        if ((tag === 'button' || tag === 'input' || tag === 'select'
          || tag === 'textarea') && !child.disabled
          && child.tabIndex !== -1) stops.push(child);
        walk(child);
      }
    };
    walk(dialog);
    if (stops.length === 0) return;
    const active = typeof document !== 'undefined'
      ? document.activeElement : null;
    let i = stops.findIndex(
      (el) => el === active || el._focused);
    if (i === -1) i = e.shiftKey ? 0 : -1;
    stops[(i + (e.shiftKey ? -1 : 1) + stops.length) % stops.length]
      .focus?.();
  });

  /* Tell the compositor where the dialog is, so it draws that piece of the
     shell above the windows — see setOverlay's own comment in state.js. The
     dialog alone, not the docking box that spans the whole output. */
  setOverlay('settings', dialog);
}

function settingsHeader() {
  const header = document.createElement('div');
  header.className = 'settings-header';

  const title = document.createElement('span');
  title.className = 'settings-title';
  title.textContent = 'Settings';
  header.append(title);

  const save = document.createElement('button');
  save.className = 'settings-save';
  save.textContent = 'Save';
  /* A display change is still provisional, so Save must not write it down.
     The compositor puts the monitors back on its own deadline unless Keep
     says they are visible, and an overlay that kept the mode nobody confirmed
     would bring the display back into it at the next start. Keep or Revert
     answers the question first — see settingsPending().
     A field the panel has refused blocks it for the same reason one step
     earlier: a save that wrote a gap the desktop never applied is a settings
     file that disagrees with the screen. */
  save.disabled = settingsSaveBlocked();
  save.title = settingsSaveTitle();
  save.addEventListener('click', (e) => {
    e.stopPropagation?.();
    if (settingsSaveBlocked()) return;
    /* Cleared here rather than left showing the last save's path: pressing
       Save twice should look like two saves, and a message that never changes
       is one nobody can tell arrived. */
    settingsSaved = null;
    settingsSaveError = null;
    send({ type: 'config.save' });
    renderSettings();
  });
  header.append(save);

  return header;
}

/* The line along the bottom. Either what the last save wrote, or the standing
 * explanation of why there is a Save button at all — which is the one thing
 * about this panel that is not obvious from looking at it. */
function settingsFooter() {
  const footer = document.createElement('div');
  footer.className = 'settings-hint';
  if (settingsSaveError !== null) {
    footer.classList.add('settings-hint-error');
    const verb = settingsSaveError.context === 'config.save'
      ? 'Not saved' : 'Not applied';
    footer.textContent = `${verb}: ${settingsSaveError.message}`;
  } else {
    footer.textContent = settingsSaved === null
      ? 'Changes apply now. Save keeps them across a restart.'
      : (settingsSaved === ''
        ? 'Saved.'
        : `Saved to ${settingsSaved}`);
  }
  return footer;
}

function settingsConfirmBar() {
  const bar = document.createElement('div');
  bar.className = 'settings-confirm';

  const text = document.createElement('span');
  text.className = 'settings-confirm-text';
  /* No countdown drawn. The number of seconds lives in the compositor
     (`OUTPUT_REVERT_AFTER`) and a copy of it here would be a second place for
     it to be wrong; what matters to somebody reading this is not how long they
     have but that doing nothing is safe. */
  text.textContent = 'Keep this display setting? It goes back on its own '
    + 'if you do nothing.';
  bar.append(text);

  const keep = document.createElement('button');
  /* Both classes: the shared one is what the CSS styles, and the confirm one
     is what the panel looks the Keep/Revert pair up by, so no unrelated
     `.settings-button` in the body can ever be answered in this one's place —
     see the caret note in renderSettings(). */
  keep.className = 'settings-button settings-confirm-button';
  keep.textContent = 'Keep';
  keep.addEventListener('click', (e) => {
    e.stopPropagation?.();
    send({ type: 'output.confirm' });
    settingsClearConfirmTimer();
    settingsConfirming = false;
    renderSettings();
  });
  bar.append(keep);

  const revert = document.createElement('button');
  revert.className = 'settings-button danger settings-confirm-button';
  revert.textContent = 'Revert';
  revert.addEventListener('click', (e) => {
    e.stopPropagation?.();
    send({ type: 'output.revert' });
    settingsClearConfirmTimer();
    settingsConfirming = false;
    renderSettings();
  });
  bar.append(revert);

  return bar;
}

/* ------------------------------------------------------------------------
 * The pieces every section is built out of
 * --------------------------------------------------------------------- */

function settingsSection(name) {
  const section = document.createElement('div');
  section.className = 'settings-section';
  const heading = document.createElement('div');
  heading.className = 'settings-heading';
  heading.textContent = name;
  section.append(heading);
  return section;
}

/* One labelled row. The label is a plain element rather than a `<label>` with
 * a `for`: the shell builds these without ids, and a `<label>` pointing at
 * nothing is worse than no label at all for anything reading the page. */
function settingsRow(label, ...controls) {
  const row = document.createElement('div');
  row.className = 'settings-row';
  const name = document.createElement('span');
  name.className = 'settings-label';
  name.textContent = label;
  row.append(name);
  const value = document.createElement('span');
  value.className = 'settings-value';
  value.append(...controls);
  row.append(value);
  return row;
}

/* A switch that says what the setting *is* rather than what it would become —
 * the reading the network picker's own toggle uses, and the only one that
 * survives the state changing under it while somebody is looking. */
function settingsToggle(on, onChange) {
  const button = document.createElement('button');
  button.className = 'settings-toggle' + (on ? ' on' : '');
  button.textContent = on ? 'On' : 'Off';
  button.addEventListener('click', (e) => {
    e.stopPropagation?.();
    onChange(!on);
  });
  return button;
}

/* A row of choices, one of them current. Used for the wallpaper fitting, the
 * scales and the rotations: all three are a handful of named values where a
 * dropdown would hide the options behind a click.
 *
 * `disabled` draws every button greyed and out of the Tab order and refuses
 * the click besides: a disabled button is not a guarantee — keyboard
 * activation and a scripted click reach the handler all the same — so the
 * handler owes the refusal the drawing already made. Its one user today is
 * the scale and rotation rows of a display that is switched off; see
 * settingsDisplays. */
function settingsChoice(options, current, onChange, disabled = false) {
  const group = document.createElement('span');
  group.className = 'settings-choice';
  for (const [value, label] of options) {
    /* Read once: what this button shows as current is what it is compared
       against on a click, so the two can never disagree. */
    const isCurrent = String(value) === String(current);
    const button = document.createElement('button');
    button.className = 'settings-option'
      + (isCurrent ? ' active' : '');
    button.textContent = label;
    button.disabled = disabled;
    if (disabled) {
      button.title = 'Turn this display on to change this setting';
    }
    button.addEventListener('click', (e) => {
      e.stopPropagation?.();
      /* The one already in use is not an edit, and saying so matters more
         for a display than anywhere else: every `output.configure` arms the
         compositor's revert, so a click on the value already on the screen
         would raise the Keep bar over a change that never happened and hold
         Save off until it lapsed. The compositor no-ops the configure, but
         the panel does not get to ask somebody to confirm a no-op. */
      if (disabled || isCurrent) return;
      onChange(value);
    });
    group.append(button);
  }
  return group;
}

/* A whole number, committed on Enter or on losing the box.
 *
 * Not on every keystroke: typing `12` over `8` passes through `1`, and a gap
 * of one pixel applied for as long as it takes to type the second digit is a
 * desktop that jumps while being configured. Escape puts the box back to what
 * the compositor last said, which is the way out of a half-typed number.
 *
 * Validation is the other way round: it runs on every keystroke, because a
 * box that only objected on the way out looked as though it had taken `-4`.
 * While it is refusing, the reason is on a line beside the box, Save is off,
 * and nothing is sent — the old behaviour put the previous number back in
 * silence, which is a value somebody typed disappearing without a word. */
function settingsNumber(value, onChange) {
  const input = document.createElement('input');
  input.type = 'number';
  input.className = 'settings-number';
  input.min = '0';
  /* The same ceiling the validator refuses past, so the box's own spinner and
     the message beside it never disagree about where the limit is. */
  input.max = String(SETTINGS_MAX_PX);
  input.value = String(value);

  const notice = settingsNotice();
  const validate = () => settingsMarkInvalid(input, notice,
    settingsWholeNumberIssue(input.value));

  /* One edit, one commit. `change` fires when the box loses the caret just
     as `blur` does, and `commit` compares against the value captured at
     render time, so the pair would otherwise send the same number twice
     and rebuild the panel twice for it. Escape clears the flag again so
     retyping the same number after backing out still goes through, since
     the compositor never saw that value. */
  let committed = false;
  const commit = () => {
    if (committed) return;
    const n = Number(String(input.value ?? '').trim());
    /* A negative one is refused by the compositor, which would come back as an
       error over a value the panel had already drawn. Refusing it here as well
       means the box simply does not accept it. The ceiling is the
       compositor's own `0..=1 << 20` — the same one a config-file or CLI gap
       already came in on — so a box the compositor filled in is never a box
       this panel refuses to send back. */
    const problem = settingsWholeNumberIssue(input.value);
    settingsMarkInvalid(input, notice, problem);
    if (problem !== null) return;
    /* Latched only by a commit that sent something. A commit over the value
       the compositor already has has nothing to send, so latching on it would
       swallow the next edit too — the box would sit there taking keystrokes
       and sending none of them until Escape put the value back. */
    if (n === value) return;
    committed = true;
    onChange(n);
  };

  input.addEventListener('keydown', (e) => {
    /* A held Enter repeats; committing twice would send the same number
       twice. The Escape below is one press's work for the same reason. */
    if (isRepeatKeydown(e)) return;
    if (isKeyChord(e, 'Enter')) {
      e.preventDefault?.();
      commit();
    } else if (isKeyChord(e, 'Escape')) {
      e.preventDefault?.();
      /* Kept out of the document's own Escape, which closes the panel: the
         first press puts a half-typed number back, and only a second one — in
         a box with nothing to put back — reaches the dialog. */
      e.stopPropagation?.();
      committed = false;
      input.value = String(value);
      settingsMarkInvalid(input, notice, null);
    }
  });
  input.addEventListener('input', validate);
  input.addEventListener('change', commit);
  input.addEventListener('blur', commit);
  return input;
}

/* ------------------------------------------------------------------------
 * The sections
 * --------------------------------------------------------------------- */

function settingsAppearance() {
  const section = settingsSection('Appearance');
  /* What this switch actually does, said on the row, because it is the one
     setting here that changes nothing the shell draws: the colour scheme goes
     out on the bus as `org.freedesktop.appearance`'s `color-scheme` and the
     GNOME theme name beside it, and what follows it is every toolkit
     application on the desk. The shell's own palette is dark, always. */
  section.append(settingsRow(
    'Dark applications',
    settingsToggle(shellConfig.dark_mode !== false, (on) => {
      send({ type: 'config.dark_mode', enabled: on });
    }),
  ));
  return section;
}

function settingsWallpaper() {
  const section = settingsSection('Wallpaper');

  const input = document.createElement('input');
  input.type = 'text';
  input.className = 'settings-text';
  input.placeholder = '~/Pictures/wall.png, ~/Videos/loop.mp4, #1a1b26, or empty for none';
  /* What the compositor resolved, which for a file is a `file://` URL rather
     than the path that was typed. Shown as it is rather than turned back into
     a path: it is what the desktop is actually loading, picture or video, and
     a panel that pretty-printed it would be showing something the compositor
     never said. A CSS value — a colour, a gradient — comes back as written. */
  input.value = typeof shellConfig.wallpaper === 'string'
    ? shellConfig.wallpaper : '';

  const notice = settingsNotice();
  const validate = () => settingsMarkInvalid(input, notice,
    settingsWallpaperIssue(input.value));

  /* The value the compositor is believed to have: what the box was drawn
     with, and then whatever was last sent from it. One edit leaves the box
     once — the browser fires `change` and then `blur` when a click takes the
     caret away, and both commit here. Enter alone was not enough: clicking
     Save takes the caret out of the box before the click lands, so a typed
     path was never committed and Save wrote the wallpaper the compositor
     already had, the panel redrawing over the path as it answered. Escape
     puts the box back and resets this, so retyping a value that was backed
     out of still goes out, since the compositor never saw it. */
  let lastSent = typeof shellConfig.wallpaper === 'string'
    ? shellConfig.wallpaper.trim() : '';
  const commit = () => {
    const problem = settingsWallpaperIssue(input.value);
    settingsMarkInvalid(input, notice, problem);
    /* Nothing goes out with a value the panel has just refused: the refusal
       is the message beside the box, and sending it anyway would put a bare
       word on the socket for the compositor to guess at. */
    if (problem !== null) return;
    /* The empty string is a real value here and means "take it away", which is
       the only way back to the shell's own gradient. */
    const next = String(input.value ?? '').trim();
    /* An untouched box is not an edit. Without this every blur would name the
       wallpaper the compositor just resolved — a `file://` URL sent straight
       back — and the config it answers with rebuilds the panel under the
       hand of somebody who was only tabbing through it. */
    if (next === lastSent) return;
    lastSent = next;
    send({ type: 'config.wallpaper', path: next });
  };
  input.addEventListener('input', validate);
  input.addEventListener('change', commit);
  input.addEventListener('blur', commit);
  input.addEventListener('keydown', (e) => {
    if (isRepeatKeydown(e)) return;
    if (isKeyChord(e, 'Enter')) {
      e.preventDefault?.();
      commit();
    } else if (isKeyChord(e, 'Escape')) {
      e.preventDefault?.();
      /* The field's own Escape, not the dialog's — see settingsNumber. */
      e.stopPropagation?.();
      input.value = typeof shellConfig.wallpaper === 'string'
        ? shellConfig.wallpaper : '';
      lastSent = String(input.value).trim();
      settingsMarkInvalid(input, notice, null);
    }
  });
  section.append(settingsRow('Picture', input));

  const modes = WALLPAPER_MODES.map((mode) => [mode, mode]);
  section.append(settingsRow(
    'Fitting',
    settingsChoice(modes, shellConfig.wallpaper_mode ?? 'fill', (mode) => {
      send({ type: 'config.wallpaper', mode });
    }),
  ));
  return section;
}

/* The selected wallpaper extension's own options, drawn as real controls from
 * the schema it registered (`descriptor.options`). Tuning an extension this way
 * writes back through `config.wallpaper_options` — the same runtime path the
 * picture uses — so it does not mean editing JSON. Nothing is drawn when no
 * extension is selected or it declared no schema. */
function settingsWallpaperExtension() {
  const name = typeof shellConfig.wallpaper_extension === 'string'
    ? shellConfig.wallpaper_extension.trim() : '';
  if (name === '') return null;
  const descriptor = wallpaperRegistry.get(name);
  const schema = descriptor && Array.isArray(descriptor.options)
    ? descriptor.options : null;
  if (!schema || schema.length === 0) return null;

  const section = settingsSection('Wallpaper extension');
  const current = shellConfig.wallpaper_options
    && typeof shellConfig.wallpaper_options === 'object'
    ? shellConfig.wallpaper_options : {};
  /* Each control writes the whole options object back with its one key changed,
     so the extension always receives a complete set rather than a fragment. */
  const setOption = (key, value) => {
    send({ type: 'config.wallpaper_options', options: { ...current, [key]: value } });
  };

  for (const opt of schema) {
    const value = current[opt.key] !== undefined ? current[opt.key] : opt.default;
    const control = settingsOptionControl(opt, value, setOption);
    if (control) section.append(settingsRow(opt.label || opt.key, control));
  }
  return section;
}

/* One option control drawn from a schema entry — the shared shape every
 * extension family that carries options (wallpaper, widget) uses, so the panel
 * reads the same `options` array the same way. `setOption(key, value)` writes
 * the changed value back through whichever runtime setter the caller owns.
 * Returns null for a type the panel does not draw. */
function settingsOptionControl(opt, value, setOption) {
  if (opt.type === 'number') {
    const input = document.createElement('input');
    input.type = 'number';
    input.className = 'settings-number';
    if (opt.min !== undefined) input.min = String(opt.min);
    if (opt.max !== undefined) input.max = String(opt.max);
    if (opt.step !== undefined) input.step = String(opt.step);
    const fallback = String(value ?? opt.default ?? 0);
    input.value = fallback;

    /* Refuse, do not clamp — the doctrine settingsNumber and
       settingsWholeNumberIssue follow for the panel's own fields. An
       extension's declared bounds are where the refusal comes from, and a
       value past them stays in the box with the reason beside it and Save
       off, rather than going out as the bound itself. The bounds were
       checked finite at registration (validOptionsSchema), so these
       comparisons are real ones. */
    const notice = settingsNotice();
    const issue = () => {
      const n = Number.parseFloat(String(input.value ?? ''));
      if (!Number.isFinite(n)) return 'Enter a number.';
      if (opt.min !== undefined && n < opt.min) return `Cannot be less than ${opt.min}.`;
      if (opt.max !== undefined && n > opt.max) return `Cannot be more than ${opt.max}.`;
      return null;
    };
    const validate = () => settingsMarkInvalid(input, notice, issue());

    /* One edit, one commit — see settingsNumber: Enter commits and the
       following blur (and the `change` it fires) must not send it again.
       Latched only by a commit that sent something, so a box refusing a
       value can still be corrected and committed. */
    let committed = false;
    const commit = () => {
      if (committed) return;
      const problem = issue();
      settingsMarkInvalid(input, notice, problem);
      if (problem !== null) return;
      const n = Number.parseFloat(String(input.value ?? ''));
      if (n !== value) { committed = true; setOption(opt.key, n); }
    };
    input.addEventListener('keydown', (e) => {
      if (isRepeatKeydown(e)) return;
      if (isKeyChord(e, 'Enter')) { e.preventDefault?.(); commit(); }
      else if (isKeyChord(e, 'Escape')) {
        e.preventDefault?.(); e.stopPropagation?.();
        committed = false;
        input.value = fallback;
        settingsMarkInvalid(input, notice, null);
      }
    });
    input.addEventListener('input', validate);
    input.addEventListener('change', commit);
    input.addEventListener('blur', commit);
    return input;
  }
  if (opt.type === 'toggle') {
    return settingsToggle(value === true, (on) => setOption(opt.key, on));
  }
  if (opt.type === 'choice' && Array.isArray(opt.choices)) {
    return settingsChoice(opt.choices.map((c) => [c, String(c)]), value,
      (v) => setOption(opt.key, v));
  }
  if (opt.type === 'text') {
    const input = document.createElement('input');
    input.type = 'text';
    input.className = 'settings-text';
    const fallback = value !== undefined ? String(value) : '';
    input.value = fallback;
    /* One edit, one commit — see settingsNumber. The latch is set only by a
       commit that sent something, so blurring (or Enter on) a box nobody
       touched sends nothing: the setter it would fire re-announces the
       config and rebuilds the panel, taking the caret from the next field. */
    let committed = false;
    const commit = () => {
      if (committed) return;
      if (input.value === fallback) return;
      committed = true;
      setOption(opt.key, input.value);
    };
    input.addEventListener('keydown', (e) => {
      if (isRepeatKeydown(e)) return;
      if (isKeyChord(e, 'Enter')) { e.preventDefault?.(); commit(); }
      else if (isKeyChord(e, 'Escape')) {
        e.preventDefault?.(); e.stopPropagation?.();
        committed = false;
        input.value = fallback;
      }
    });
    input.addEventListener('change', commit);
    input.addEventListener('blur', commit);
    return input;
  }
  return null;
}

/* Each custom bar widget's own options, drawn from the schema it registered
 * (`descriptor.options`) with the same controls the wallpaper extension uses.
 * A widget is placed by a `bar_items` override or a `bar_widgets` entry; the
 * override wins when present, exactly as the bar draws it. Tuning a widget
 * writes the whole bar list back through `config.bar_items` /
 * `config.bar_widgets` with that one entry's options changed, which remounts
 * the widget on the new values — the same remount a config edit causes.
 * Nothing is drawn for a widget that declared no schema, or when no custom
 * widget is on the bar. */
function settingsWidgetExtensions() {
  const overridden = Array.isArray(shellConfig.bar_items);
  const list = overridden
    ? shellConfig.bar_items
    : (Array.isArray(shellConfig.bar_widgets) ? shellConfig.bar_widgets : []);
  const setter = overridden ? 'config.bar_items' : 'config.bar_widgets';
  const payloadKey = overridden ? 'items' : 'widgets';

  /* The custom entries that declared a schema, in bar order. The same name may
   * sit twice (two world clocks, say); each is its own instance with its own
   * options, so they are drawn separately and labelled by occurrence. */
  const instances = [];
  list.forEach((entry, index) => {
    if (!entry || typeof entry !== 'object' || entry.type !== 'custom'
        || typeof entry.name !== 'string') return;
    const descriptor = widgetRegistry.get(entry.name);
    const schema = descriptor && Array.isArray(descriptor.options)
      ? descriptor.options : null;
    if (!schema || schema.length === 0) return;
    instances.push({ entry, index, schema });
  });
  if (instances.length === 0) return null;

  const section = settingsSection('Widget extensions');
  const occurrences = new Map();
  for (const { entry, index, schema } of instances) {
    const seen = (occurrences.get(entry.name) ?? 0) + 1;
    occurrences.set(entry.name, seen);
    const total = instances.filter((i) => i.entry.name === entry.name).length;
    const heading = total > 1 ? `${entry.name} (${seen})` : entry.name;
    const current = entry.options && typeof entry.options === 'object'
      ? entry.options : {};
    /* The whole list goes back with this one entry's options changed, so the
       compositor replaces the bar list and the widget remounts on the new
       options rather than updating in place. */
    const setOption = (key, value) => {
      const next = list.slice();
      next[index] = { ...entry, options: { ...current, [key]: value } };
      send({ type: setter, [payloadKey]: next });
    };
    const group = settingsSection(heading);
    for (const opt of schema) {
      const value = current[opt.key] !== undefined ? current[opt.key] : opt.default;
      const control = settingsOptionControl(opt, value, setOption);
      if (control) group.append(settingsRow(opt.label || opt.key, control));
    }
    section.append(group);
  }
  return section;
}

function settingsGaps() {
  const section = settingsSection('Gaps');
  const gaps = shellConfig.gaps ?? {};
  /* The shell's own defaults, which is what an absent field means — the same
     numbers `applyGaps` falls back to. Drawing a blank box for "not set" would
     be a panel that cannot say what the desktop is currently doing. */
  section.append(settingsRow('Between windows', settingsNumber(
    gaps.inner ?? 8, (inner) => send({ type: 'config.gaps', inner }),
  )));
  section.append(settingsRow('Around the edge', settingsNumber(
    gaps.outer ?? 0, (outer) => send({ type: 'config.gaps', outer }),
  )));
  section.append(settingsRow('Drop for a lone window', settingsToggle(
    gaps.smart === true, (smart) => send({ type: 'config.gaps', smart }),
  )));
  return section;
}

function settingsBorder() {
  const section = settingsSection('Window border');
  const border = shellConfig.border ?? {};
  section.append(settingsRow('Corner radius', settingsNumber(
    border.radius ?? 6, (radius) => send({ type: 'config.border', radius }),
  )));
  section.append(settingsRow('Thickness', settingsNumber(
    border.width ?? 2, (width) => send({ type: 'config.border', width }),
  )));
  section.append(settingsRow('Square a lone window', settingsToggle(
    border.smart === true, (smart) => send({ type: 'config.border', smart }),
  )));
  return section;
}

/* How a mode is written on a button: the size, and the rate to one decimal.
 *
 * One decimal rather than none because 143.998 and 144 are two different
 * modes on plenty of panels and a list showing both as "144" is a list with
 * two identical rows in it. Not three decimals, which is the kernel's own
 * precision and is noise on a button. */
function settingsModeLabel(mode) {
  const hz = (mode.refresh ?? 0) / 1000;
  return `${mode.width}×${mode.height} @ ${hz.toFixed(1)} Hz`;
}

function settingsDisplays() {
  const section = settingsSection('Displays');

  if (physicalOutputs.size === 0) {
    const empty = document.createElement('div');
    empty.className = 'settings-empty';
    empty.textContent = 'No displays.';
    section.append(empty);
    return section;
  }

  if (outputs.size > 1) {
    section.append(settingsRow('Arrange', settingsChoice([
      ['horizontal', 'Horizontal'],
      ['vertical', 'Vertical'],
    ], '', (direction) => {
      for (const request of settingsArrangementRequests(direction)) send(request);
    })));
  }

  for (const [name, output] of physicalOutputs) {
    const heading = document.createElement('div');
    heading.className = 'settings-display';
    /* The connector name is what everything else calls this monitor — the
       config file's `outputs` block, `viewport msg`, the log — so it is the
       name on the panel too, with the model beside it for the person who has
       two of the same connector and one of them is the television. */
    heading.textContent = output.info?.model
      ? `${name} — ${output.info.model}`
      : name;
    section.append(heading);

    section.append(settingsRow('Enabled', settingsToggle(
      output.info?.enabled !== false,
      (enabled) => {
        send({ type: 'output.configure', name, enabled });
        settingsPending();
      },
    )));

    const mirrorChoices = [['', 'Independent']];
    for (const [other, candidate] of physicalOutputs) {
      if (other !== name && candidate.info?.enabled !== false
          && candidate.info?.role !== 'mirror-sink') {
        mirrorChoices.push([other, `Mirror ${other}`]);
      }
    }
    section.append(settingsRow('Mirror', settingsChoice(
      mirrorChoices, output.info?.mirror_source ?? '', (mirror) => {
        send({ type: 'output.configure', name, mirror });
      },
    )));

    section.append(settingsRow('Variable refresh', settingsChoice([
      ['off', 'Off'],
      ['always', 'Always'],
      ['fullscreen', 'Fullscreen'],
      ['game-or-video', 'Game or video'],
    ], output.info?.vrr ?? 'off', (vrr) => {
      send({ type: 'output.configure', name, vrr });
    })));

    /* A display that is off is drawn with its geometry rows shut.
     *
     * The compositor maps a head back into the space the moment a mode, a
     * scale or a rotation is named for it — `output_configure` applies the
     * geometry and `map_output_at` puts it on screen, revert window and all
     * (`apply/output.rs`) — so one of these rows used on a switched-off
     * monitor does not pre-configure a standby screen, it turns the screen
     * on under somebody who asked for it dark. The rows stay drawn, disabled,
     * with the value the head carries lit: what the monitor is set to is
     * still worth seeing, and the way back is the Enabled switch just above,
     * which is the one control that stays live. */
    const displayOff = output.info?.enabled === false;

    section.append(settingsRow('Mode', settingsModeSelect(name, output, displayOff)));

    section.append(settingsRow('Scale', settingsChoice(
      SETTINGS_SCALES.map((scale) => [scale, `${scale}×`]),
      output.info?.scale ?? 1,
      (scale) => {
        send({ type: 'output.configure', name, scale });
        settingsPending();
      },
      displayOff,
    )));

    const recommended = recommendedOutputScale(output.info);
    if (recommended !== null) {
      const useRecommended = document.createElement('button');
      useRecommended.className = 'settings-button';
      useRecommended.textContent = `Use ${recommended}×`;
      useRecommended.disabled = displayOff;
      if (displayOff) {
        useRecommended.title = 'Turn this display on to change this setting';
      }
      useRecommended.addEventListener('click', (e) => {
        e.stopPropagation?.();
        if (displayOff) return;
        send({ type: 'output.configure', name, scale: recommended });
        settingsPending();
      });
      section.append(settingsRow('Recommended scale', useRecommended));
    }

    section.append(settingsRow('Rotation', settingsChoice(
      SETTINGS_TRANSFORMS,
      output.info?.transform ?? 'normal',
      (transform) => {
        send({ type: 'output.configure', name, transform });
        settingsPending();
      },
      displayOff,
    )));
  }

  return section;
}

function settingsModeSelect(name, output, disabled = false) {
  const modes = Array.isArray(output.info?.modes) ? output.info.modes : [];
  if (modes.length === 0) {
    const none = document.createElement('span');
    none.className = 'settings-muted';
    /* A backend with no mode list is the nested and headless ones, where the
       size is whatever the window or the flag said. Saying so is better than
       an empty dropdown, which reads as a bug. */
    none.textContent = 'fixed by the backend';
    return none;
  }

  const select = document.createElement('select');
  select.className = 'settings-select';
  select.disabled = disabled;
  if (disabled) {
    select.title = 'Turn this display on to change this setting';
  }
  for (const mode of modes) {
    const option = document.createElement('option');
    /* The value carries the three numbers rather than an index into the list,
       because the list is rebuilt from every `output.layout` and an index into
       yesterday's list is a mode nobody asked for. */
    option.value = `${mode.width}x${mode.height}@${mode.refresh}`;
    option.textContent = settingsModeLabel(mode)
      + (mode.preferred ? ' (preferred)' : '');
    if (mode.current) option.selected = true;
    select.append(option);
  }
  select.value = currentModeValue(modes);
  select.addEventListener('change', (e) => {
    e.stopPropagation?.();
    /* A switched-off display's mode row is drawn shut (see settingsDisplays);
       the native `disabled` already keeps it out of reach, and this is the
       same refusal at the handler, for a change event that arrives anyway. */
    if (disabled) return;
    const [size, refresh] = String(select.value ?? '').split('@');
    const [width, height] = size.split('x');
    const w = Number(width);
    const h = Number(height);
    const hz = Number(refresh);
    /* The options are built from the compositor's own mode list, so this is
       defence in depth rather than an expected path: a malformed entry must
       not reach the compositor as a `null` (NaN serialized) it has to refuse
       over a value this panel already drew. */
    if (!Number.isInteger(w) || !Number.isInteger(h) || !Number.isInteger(hz)
        || w <= 0 || h <= 0 || hz <= 0) return;
    send({
      type: 'output.configure',
      name,
      mode: {
        width: w,
        height: h,
        refresh: hz,
      },
    });
    settingsPending();
  });
  return select;
}

/* Which option is the one on screen now, as the value the `<option>`s carry.
 *
 * Empty when the compositor named no current mode, which leaves the browser on
 * the first option — the same thing a `<select>` with nothing selected does
 * anyway, and better than selecting a mode the display is not in. */
function currentModeValue(modes) {
  const current = modes.find((mode) => mode.current);
  return current
    ? `${current.width}x${current.height}@${current.refresh}`
    : '';
}
