/* SPDX-License-Identifier: MIT
 *
 * The launcher.
 *
 * The list is the compositor's: the shell is a web page, and a web page
 * cannot read XDG_DATA_DIRS any more than it can read /proc. The compositor
 * scans the .desktop directories, filters on the text typed here, and sends
 * back the rows to draw — a name, an icon already resolved to a data: URL,
 * and what the entry says it is for. What this file owns is the list and the
 * filter field, and what it sends back is the filter and the id of the row
 * that was chosen. The command line never crosses the wire: the compositor
 * starts what it scanned, with an activation token minted for the process,
 * so the window that appears opens focused rather than behind whatever the
 * user moved on to.
 *
 * The filter field is real typed text, on the same terms as the network
 * picker's passphrase box: the shell only has the keyboard once something
 * gives it the keyboard, so the picker asks for it when it opens and hands
 * it back to the window that had it when it goes away.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

let launcherOpen = false;
let launcherApps = [];
let launcherFilter = '';
/* The list the rows are drawn from, counted in queries. A launch carries it
   back: a query is sent on every keystroke and not waited for, so the list a
   row is drawn from may be replaced before the Enter that chose it lands —
   and a launch the compositor has moved past is refused rather than started. */
let launcherGeneration = 0;
/* The list container of the open dialog. The dialog is built once when the
 * picker opens and the list rebuilt on every answer, so the field being typed
 * into survives its own keystrokes. */
let launcherListEl = null;
/* The dialog itself, kept for the same reason the list is: it outlives every
 * answer, and the rectangle the compositor is given is measured off it. Its
 * height follows the list, so a measurement taken when the picker opened is
 * the height of a list that is no longer there. */
let launcherDialogEl = null;

/* Open it, or take it down. Bound to Mod4+d by default, which arrives here as
 * a shell command — the compositor routes the keys, so this is never a key
 * handler. */
function toggleLauncher() {
  if (launcherOpen) {
    closeLauncher();
    return;
  }
  launcherOpen = true;
  /* The other pickers go, the way a menu does: two dialogs over the same
     windows is two answers to one question, and the clipboard picker's rows
     and the centre's are drawn in the same place this list is. */
  closeClipboard();
  closeNotificationCentre();
  /* The last list is kept, not reset: the picker opens on what it last showed,
     and the query it sends answers with the full list a moment later — the
     filter was emptied on the close. The old rows are the ones the scanner
     holds in memory either way, so the wait for the answer costs nothing. */
  /* Take the keyboard, remembering who had it. Both halves are keys.js's
     now, on the same terms every other surface gets them — this file had the
     only copy of that dance and the network picker had the second. */
  keyNavOpen('launcher');
  send({ type: 'launcher.query', filter: launcherFilter || undefined });
  renderLauncher();
}

function closeLauncher() {
  if (!launcherOpen) return;
  launcherOpen = false;
  /* The typed filter is dropped on the way out, so the next Mod4+d starts
     from an empty field: a launcher left standing at a half-typed word from
     the last invocation is a word re-typed or deleted, not a picker. The list
     itself stays, so the rows are there the moment it opens again. */
  launcherFilter = '';
  /* Gives the keyboard back to whatever had it — see keyNavClose. */
  keyNavClose('launcher');
  launcherListEl = null;
  launcherDialogEl = null;
  launcherEl.replaceChildren();
  launcherEl.hidden = true;
  setOverlay('launcher', null);
}

/* What the compositor last answered. The list container alone is rebuilt —
 * the dialog around it, and the filter field inside it, must not be: a
 * rebuild on every keystroke would throw away the field that is being typed
 * into, halfway through a word. */
function applyLauncher(apps, generation) {
  const next = Array.isArray(apps) ? apps : [];
  /* A query the compositor has moved past answers older than the list on
     screen — the keystrokes kept coming while it was being built, like the
     compositor's own drop in launcher_apply. It must not overwrite the
     list a newer query already drew, or bump the generation a launch
     would carry back: the list being chosen from is the newer one. An
     equal generation is the same answer redelivered, not a stale one. */
  if (typeof generation === 'number' && generation < launcherGeneration) return;
  /* While the picker is being typed in, a generation that has been
     superseded is not known here, so the keystroke could not have stamped
     `launcherGeneration` with anything newer than the answer in hand — it
     still carries the last list's. Whatever that answer is for, it is not
     the filter now in the field (the empty one reads "No applications
     found", the filtered one "Nothing matches …"), so while the picker is
     open an empty answer for a non-empty filter is a stale draw: leave the
     rows as they are and let the answer to the pending query replace them,
     rather than blanking a list the user is about to choose from. The
     empty case that is real is a non-empty filter's own newer answer,
     which arrives at a strictly greater generation and clears the list
     below. When the picker is closed nothing is drawn anyway, and an empty
     answer there is genuinely empty: the reopened picker must open on it,
     not on a list a filter already ruled out. */
  const staleEmpty = launcherOpen && launcherFilter !== '' && next.length === 0
    && typeof generation === 'number' && generation === launcherGeneration;
  if (staleEmpty) return;
  const wasOpen = launcherOpen;
  if (typeof generation === 'number') launcherGeneration = generation;
  /* Identity, not position, across a redraw: the highlighted row's name is
     what the keyboard is on, and a list that reorders or shrinks under it
     keeps the highlight on that row. An id is an index into the answer it
     arrived in, so it cannot name a row in the next one. A row that has
     fallen out of the list clamps, by keyNavRefresh's own clamping. */
  const indexBefore = keyNavIndex('launcher');
  const selectedName = launcherApps[indexBefore]?.name;
  launcherApps = next;
  if (wasOpen && selectedName !== undefined) {
    const follow = launcherApps.findIndex((app) => app.name === selectedName);
    if (follow >= 0 && follow !== indexBefore) {
      keyNavSelect('launcher', follow);
    }
  }
  if (!launcherOpen) return;
  renderLauncherList();
}

function renderLauncher() {
  launcherEl.replaceChildren();
  launcherEl.hidden = false;

  /* Over the output being looked at, rather than centred across all of them:
     the shell is one page spanning the whole layout, so a dialog centred in
     it lands in the middle of the desk — between two monitors, on the usual
     two-monitor desk. `#launcher` is only the docking box; the dialog inside
     it is what the flex rules put where a launcher is looked for. */
  dockToOutput(launcherEl);

  const dialog = document.createElement('div');
  dialog.className = 'launcher-dialog';
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  dialog.setAttribute('aria-label', 'Launcher');

  /* A click inside the dialog must not reach the document listener that
     closes pickers — including a click on the field itself, which is how
     somebody puts the caret back where they left it. */
  dialog.addEventListener('click', (e) => e.stopPropagation?.());

  const input = document.createElement('input');
  input.type = 'text';
  input.className = 'launcher-input';
  input.placeholder = 'Type to filter';
  input.value = launcherFilter;
  input.setAttribute('role', 'combobox');
  input.setAttribute('aria-label', 'Filter applications');
  input.setAttribute('aria-expanded', 'true');
  input.addEventListener('input', () => {
    const filter = String(input.value ?? '');
    if (filter === launcherFilter) return;
    launcherFilter = filter;
    /* Back to the top: the list about to arrive is a different list, and
       leaving the highlight on row four of the old one would start whatever
       happened to land there. */
    keyNavSelect('launcher', 0);
    send({ type: 'launcher.query', filter });
  });
  dialog.append(input);

  const list = document.createElement('div');
  list.className = 'launcher-list';
  list.setAttribute('role', 'listbox');
  list.setAttribute('aria-label', 'Applications');
  launcherListEl = list;
  dialog.append(list);

  const hint = document.createElement('div');
  hint.className = 'launcher-hint';
  hint.textContent = '↑↓ choose · Enter launch · Esc close';
  dialog.append(hint);

  launcherEl.append(dialog);
  launcherDialogEl = dialog;

  /* The keys go on the field rather than on the dialog, and the rows are
     named rather than found under it: this is the one surface whose dialog
     outlives its own list. The field is where the keyboard is — it is real
     typed text — and a second listener on the dialog would see every press
     again as it bubbled up out of the field. */
  bindKeyNav('launcher', dialog, {
    keysOn: input,
    focus: input,
    /* And the caret stays in it. The list is rebuilt on the answer to every
       keystroke, and a refresh that focused the highlighted row would take
       the caret out of the field the character after this one was going to
       land in. */
    field: true,
    rows: () => keyNavRows(launcherListEl),
    dismiss: closeLauncher,
    activate: () => launchSelected(),
  });

  renderLauncherList();
  input.focus?.();
}

function renderLauncherList() {
  const list = launcherListEl;
  if (!list) return;
  list.replaceChildren();

  if (launcherApps.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'launcher-empty';
    /* Two reasons for an empty list and the shell cannot tell them apart, so
       it says the one that is true either way. */
    empty.textContent = launcherFilter
      ? `Nothing matches “${launcherFilter}”.`
      : 'No applications found.';
    list.append(empty);
  } else {
    launcherApps.forEach((app) => {
      const row = document.createElement('button');
      row.className = 'launcher-row';
      /* Named for the reader rather than left to the row's own text: the icon
         is a letter where the entry had no picture, and "F Firefox web,
         browser" is what a reader would otherwise say. */
      keyNavRowEl(row, app.detail ? `${app.name}, ${app.detail}` : app.name);

      const icon = document.createElement('span');
      icon.className = 'launcher-icon';
      const iconUrl = typeof safeImageUrl === 'function' ? safeImageUrl(app.icon) : '';
      if (iconUrl) {
        const img = document.createElement('img');
        img.src = iconUrl;
        img.alt = '';
        icon.append(img);
      } else {
        /* The tray's fallback for an item with no icon: a letter. */
        icon.textContent = (app.name || '?').trim().charAt(0).toUpperCase();
      }
      row.append(icon);

      const text = document.createElement('span');
      text.className = 'launcher-text';
      const name = document.createElement('span');
      name.className = 'launcher-name';
      name.textContent = app.name;
      text.append(name);
      if (app.detail) {
        const detail = document.createElement('span');
        detail.className = 'launcher-detail';
        detail.textContent = app.detail;
        text.append(detail);
      }
      row.append(text);

      row.addEventListener('click', (e) => {
        e.stopPropagation?.();
        launchApp(app.id);
      });
      list.append(row);
    });
  }

  /* The highlight painted back on, and the row it lands on scrolled into
     view. The list was just replaced, so nothing on the old elements survives
     — see keys.js on why the index is kept out here rather than on them. With
     nothing drawn the field stops pointing at a row, because there are none:
     skipping this left `aria-activedescendant` naming the row that was under
     the keyboard before the filter emptied the list, so a screen reader went
     on reading an application that is no longer drawn. */
  keyNavRefresh('launcher');
  /* And the box those rows made: the dialog is the same element it was before
     the answer, but its height follows the list — see reportLauncherRect. */
  reportLauncherRect();
}

/* Where the dialog is, so the compositor can draw that piece of the page above
 * the windows — see setOverlay's own comment in state.js. The dialog alone,
 * not the docking box that spans the whole output.
 *
 * Measured again on every answer, not once when the picker opens. The dialog
 * outlives the list it holds (see applyLauncher), so a list that got shorter
 * leaves the rectangle at the height it had — and the page under a dialog that
 * is no longer that tall is the desktop's own wallpaper, which the compositor
 * then draws in front of the window the picker is over. That band of wallpaper
 * below the last row is the one a filter used to leave on screen. */
function reportLauncherRect() {
  if (launcherDialogEl) setOverlay('launcher', launcherDialogEl);
}

function launchSelected() {
  if (launcherApps.length === 0) return;
  const app = launcherApps[Math.min(keyNavIndex('launcher'), launcherApps.length - 1)];
  launchApp(app.id);
}

function launchApp(id) {
  /* The generation the row was drawn from, so the compositor can tell a
     launch for the list on screen from one for the list a query that has not
     been answered yet replaced. */
  send({ type: 'launcher.launch', id, generation: launcherGeneration });
  closeLauncher();
}
