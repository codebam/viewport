/* SPDX-License-Identifier: MIT
 *
 * Battery widget picker: the power profile list and the power rows.
 *
 * UPower and the profiles daemon live on the bus, which the page cannot
 * reach. The compositor reads both and sends `power.update`; this file
 * draws the list, then the rows that are always on — suspend, power off,
 * reboot, quit — and sends `power.profile`, `power.action` or `quit` back.
 * The percentage itself is painted by bar.js.
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

function togglePowerPicker() {
  if (powerOpen) {
    closePowerPicker();
    return;
  }
  /* The other docked pickers go, for the reason toggleNetworkPicker gives for
     closing Bluetooth: they dock to the same output with both radios
     transmitting, and the newer one takes the keyboard — which leaves the
     older listed, scanning, and reachable by neither the arrows nor Escape.
     Before `keyNavOpen` rather than after, because closing a surface hands
     the keyboard back to the window and opening one asks for it: reversed,
     the hand-back would arrive last and take the keys off the picker that
     just opened. */
  closeNetworkPicker();
  closeBluetoothPicker();
  powerOpen = true;
  /* The keyboard, so the arrow keys reach the rows rather than the window
     under the dialog. The battery widget opens this with the pointer, which
     is exactly why it needed asking for: a surface opened by a click has no
     reason to have the keyboard and every reason to need it. See keys.js. */
  keyNavOpen('power');
  renderPowerPicker();
}

function closePowerPicker() {
  if (!powerOpen) return;
  powerOpen = false;
  keyNavClose('power');
  powerEl.replaceChildren();
  powerEl.hidden = true;
  setOverlay('power', null);
}

/* What each profile the daemon offers does, in one line. The names say
   nothing on their own — `balanced` is a word, not a policy — and a picker
   that listed them bare was asking somebody to guess which knob they were
   turning. Only the three names the daemon today defines get a sentence;
   any other name it offers later (a vendor profile, say) draws no detail
   rather than a wrong one. */
const POWER_PROFILE_DESCRIPTIONS = {
  'power-saver': 'Saves battery, at some speed',
  'balanced': 'A balance of speed and battery',
  'performance': 'Full speed, uses more battery',
};

/* One line explaining a profile, or '' when the name is one this page has no
   sentence for. Kept separate from the row so a test can state the mapping
   exactly, the way notificationAge is stated. */
function powerProfileDescription(name) {
  return POWER_PROFILE_DESCRIPTIONS[name] ?? '';
}

/* UPower's estimate, as a duration: `2h 15m`, `45m`, or `2h` when the
   minutes are nothing. Seconds never survive into a duration somebody is
   planning around — an estimate that is wrong by a minute is not made
   truer by being stated to the second — and a sub-minute remainder rounds
   up rather than down to nothing: `0m` would read as "no time left" for a
   battery UPower still calls good for most of a minute. Unknown — absent,
   non-finite, or not positive — is '' rather than a guess, and the caller
   hides the whole line then: a picker that says "about —" is worse than one
   that says nothing. */
function formatBatteryDuration(seconds) {
  if (!Number.isFinite(seconds) || seconds <= 0) return '';
  const totalMinutes = Math.ceil(seconds / 60);
  const hours = Math.floor(totalMinutes / 60);
  const minutes = totalMinutes % 60;
  if (hours === 0) return `${minutes}m`;
  return minutes === 0 ? `${hours}h` : `${hours}h ${minutes}m`;
}

/* The line under the profiles: how long this battery is expected to last, or
   to take to fill. Empty when nothing truthful can be said — no battery, a
   snapshot with no percentage, or UPower declining to estimate — so the
   caller appends nothing at all rather than an empty row, and a discharging
   battery with no estimate draws no line at all (the percentage is already
   on the bar, and a bare `87%` here would say nothing the bar did not). The
   state picks the field, not the other way round: a discharging battery's time to full
   is the number UPower keeps from the last charge, and quoting it as time
   remaining would be a lie with the right units. */
function batteryTimeText(battery) {
  if (!battery || !(battery.percentage >= 0)) return '';
  const pct = Math.round(battery.percentage);
  if (battery.state === 'charging') {
    const left = formatBatteryDuration(battery.time_to_full);
    return left ? `${pct}% — about ${left} to full` : `${pct}% — charging`;
  }
  if (battery.state === 'full') return `${pct}% — full`;
  if (battery.state === 'empty') return `${pct}% — empty`;
  const left = formatBatteryDuration(battery.time_to_empty);
  return left ? `${pct}% — about ${left} left` : '';
}

function applyPower(snapshot) {
  powerState = snapshot && typeof snapshot === 'object' ? snapshot : null;
  /* The low-battery warnings ride this path, not the widget's paint: a
     laptop with a lid policy and no battery widget on the bar still has a
     battery to warn about, and the compositor sends the snapshot for it
     (see `handle_power`). Driving the check from here — once per sample,
     ahead of the paint — keeps the \"no battery\" re-arm in one place
     (`checkLowBattery`) instead of duplicated in `batteryText`, which then
     only formats the percentage. `typeof` because power.js loads after
     bar.js, so the lookup is at call time. */
  if (typeof checkLowBattery === 'function') checkLowBattery();
  renderBarsWidgets();
  if (powerOpen) renderPowerPicker();
}

function renderPowerPicker() {
  powerEl.replaceChildren();
  powerEl.hidden = false;

  /* Over the output being looked at, rather than centred across all of them —
     see renderClipboard's own comment for why 50%/50% is the wrong centre on
     a multi-monitor desk. `#power-picker` is only the docking box; the dialog
     inside it is what `.power-dialog`'s flex centring puts in the middle of
     that box. */
  dockToOutput(powerEl);

  const dialog = document.createElement('div');
  dialog.className = 'power-dialog';
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  dialog.setAttribute('aria-label', 'Power');
  /* A click inside the dialog must not reach the document listener that
     closes pickers. The rows already stop their own, but the dialog now has
     gaps between them that a click can land in — a separator, the padding
     around the list — and closing on those would be a surface that dismissed
     itself when somebody clicked next to the row they were aiming at. */
  dialog.addEventListener('click', (e) => e.stopPropagation?.());

  const list = document.createElement('div');
  list.className = 'power-list';
  /* A radiogroup, not a listbox: the profiles are a single choice with one
     in force, which is what `radio`/`aria-checked` say and what `option`
     cannot — an `option` has no checked state to carry, so the previous
     `listbox` + `aria-checked` pairing was a role contradicting its own
     attribute, and a reader that honoured the role would stay silent about
     the one fact the row exists to say. */
  list.setAttribute('role', 'radiogroup');
  list.setAttribute('aria-label', 'Power profiles');

  const profiles = powerState?.profiles ?? [];
  if (profiles.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'power-empty';
    empty.textContent = 'No power profiles.';
    list.append(empty);
  }

  for (const name of profiles) {
    const row = document.createElement('button');
    row.className = 'power-row';
    /* One comparison, read once: it paints `.active`, it sets the checked
       state, and it decides whether the click below is a change — so the
       row that looks current is the row that does nothing. */
    const isCurrent = name === powerState?.profile;
    if (isCurrent) row.classList.add('active');
    /* Name and its one-line explanation, as network.js splits a row into a
       label and a detail. The name stays the row's own text — a keyboard
       reader given only the bare button text would hear the explanation and
       not the choice — so the two are separate children and the row reads
       "power-saver Saves battery, at some speed" whole. A name with no
       sentence for it draws no detail span at all, exactly as a battery with
       no estimate draws no line below. */
    const label = document.createElement('span');
    label.className = 'power-label';
    label.textContent = name;
    row.append(label);
    const description = powerProfileDescription(name);
    if (description) {
      const detail = document.createElement('span');
      detail.className = 'power-detail';
      detail.textContent = description;
      row.append(detail);
    }
    keyNavRowEl(row, description ? `${name}, ${description}` : name, 'radio');
    /* Which profile is in force, said rather than only coloured: `.active`
       paints a row and nothing in the accessibility tree carries a class.
       `aria-checked` is the radio's own state attribute — valid here in a
       way it never was on an `option` — and `keyNavRefresh` leaves it alone,
       stamping `aria-selected` only on the `option` rows whose chosen-ness
       that attribute owns. */
    row.setAttribute('aria-checked', isCurrent ? 'true' : 'false');
    row.addEventListener('click', (e) => {
      e.stopPropagation?.();
      /* Already in force is not a change: re-sending `power.profile` would
         tell the daemon to set what it already has set, for no reason but
         that somebody clicked the row they were already on. The picker
         still comes down — closing on a no-op choice is not a failure to
         act, it is the answer being "yes, that one". */
      if (isCurrent) {
        closePowerPicker();
        return;
      }
      send({ type: 'power.profile', profile: name });
      closePowerPicker();
    });
    list.append(row);
  }
  dialog.append(list);

  /* How long the battery is reckoned to last (or to take filling), said once
     above the verbs rather than repeated on every profile row: it is a fact
     about the battery, not about the choice, and repeating it would make the
     estimate look like it differed per profile. Absent when UPower gave no
     estimate worth quoting — no battery, or a state with no number — so a
     picker on a machine with nothing to estimate draws no empty row. */
  const timeText = batteryTimeText(powerState?.batteries?.[0]);
  if (timeText) {
    const time = document.createElement('div');
    time.className = 'power-time';
    time.textContent = timeText;
    dialog.append(time);
  }

  /* The rows that are on whether or not the daemon offered a profile: a
     machine with a lid set to off and no battery daemon is still a machine,
     and there is still one thing that asks it to lie down, to go away, and to
     come back. Suspend is the same call the lid policy makes on a hinge close;
     power off and reboot are its siblings; and quitting is this compositor's
     own move, which goes out as its own message rather than a fourth verb —
     two ways to leave would mean two things, and only one of them is true. */
  const sep = document.createElement('div');
  sep.className = 'power-sep';
  dialog.append(sep);

  const verbs = [
    /* Lock first, because it is the only one of these that is not a way of
       ending the session, and it is the one somebody reaches for most. It
       sends `session.lock` rather than a `power.action` verb: the other three
       go out to logind, and locking is this compositor's own move — what it
       means is `idle.lock_command` if the config names one and the shell's own
       lock screen if it does not, and that decision lives in one place on the
       compositor's side (`lock_session`) rather than being made here. */
    ['Lock', 'lock', false],
    ['Suspend', 'suspend', false],
    ['Power Off', 'poweroff', true],
    ['Reboot', 'reboot', true],
    ['Quit', 'quit', true],
  ];
  for (const [label, verb, danger] of verbs) {
    const row = document.createElement('button');
    row.className = 'power-row' + (danger ? ' danger' : '');
    row.textContent = label;
    /* No role: these are commands on their own, below the radiogroup and
       outside any list. `keyNavRowEl`'s default `option` would announce
       them as choices in a list that does not contain them. */
    keyNavRowEl(row, undefined, null);
    row.addEventListener('click', (e) => {
      e?.stopPropagation?.();
      if (verb === 'lock') {
        send({ type: 'session.lock' });
      } else if (verb === 'quit') {
        /* Nothing asks the page to save on the way out, and the debounced save
           may still be waiting: the compositor exits and that second of
           arrangement goes with it. The save is in front of the quit in the
           same stream, so it is handled first. */
        flushSessionSave();
        send({ type: 'quit' });
      } else {
        /* Powering off and rebooting end the session too, and take the same
           pending second with them. Suspend does not: the session comes back
           and the timer still reaches the compositor. */
        if (verb === 'poweroff' || verb === 'reboot') flushSessionSave();
        send({ type: 'power.action', action: verb });
      }
      closePowerPicker();
    });
    dialog.append(row);
  }

  powerEl.append(dialog);

  /* Arrows to choose, Enter to do it, Escape to change your mind. No Delete
     verb: nothing in this list can be forgotten, and three of the four rows
     end the session. */
  bindKeyNav('power', dialog, { dismiss: closePowerPicker });

  /* Tell the compositor where the dialog is, so it draws that piece of the
     shell above the windows — see setOverlay's own comment in state.js. The
     dialog alone, not the docking box that spans the whole output. */
  setOverlay('power', dialog);
}
