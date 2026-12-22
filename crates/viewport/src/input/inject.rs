// SPDX-License-Identifier: GPL-3.0-or-later
//
// Synthetic input injection for the control socket, on-screen keyboard,
// remote-desktop portal, and libei/device-disconnect key release sweeps.

use smithay::backend::input::{Axis, AxisSource, ButtonState, InputTime};
use smithay::input::keyboard::FilterResult;
use smithay::input::pointer::AxisFrame;
use smithay::utils::SERIAL_COUNTER;

use super::{shortcut, take_suppressed, web_key, Action};
use crate::state::ViewportState;

/// The protocol slot a scripted touch names.
///
/// libinput reports an `Option<u32>`; a script names a finger as `0`, `1`.
/// `None` is the unnamed single-touch slot, which a script has no reason to
/// ask for.
fn inject_touch_slot(slot: u32) -> smithay::backend::input::TouchSlot {
    smithay::backend::input::TouchSlot::from(Some(slot))
}

impl ViewportState {
    /// A key from the control socket rather than from libinput.
    ///
    /// Through `KeyboardHandle::input` and `shortcut` like the real path, so a
    /// scripted chord is filtered by the code a typed one is filtered by — a
    /// test that took its own route would be testing its own route. What it
    /// deliberately does not carry is the rest of `process_input_event`: idle
    /// activity, the screen coming back on, the shell's own key forwarding.
    /// This is for driving the compositor's chords, not for pretending to be a
    /// keyboard.
    pub fn inject_key(&mut self, keycode: u32, pressed: bool) {
        // The same floor as the physical key path: a grab installed after the
        // lock must not receive the on-screen keyboard's keys either.
        if self.locked {
            self.release_input_grabs();
            self.refocus_lock();
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.note_user_action_serial(serial);
        let time = InputTime::now();
        let state_bit = if pressed {
            smithay::backend::input::KeyState::Pressed
        } else {
            smithay::backend::input::KeyState::Released
        };
        // evdev codes are offset by 8 from xkb's, which is the difference
        // between what libinput reports and what a keymap is written against.
        let code = smithay::input::keyboard::Keycode::new(keycode.saturating_add(8));
        // `inject_key` is reachable from the page through `osk.key`, so the
        // lock rule has to live here as well as in the physical key path.
        // Captured before the call rather than read in the closure: `input`
        // borrows this state mutably.
        let locked = self.locked;
        let picker_open = self.picker.is_some();
        let action = keyboard.input::<Option<Action>, _>(
            self,
            code,
            state_bit,
            serial,
            time,
            move |state, modifiers, handle| {
                let keysym = handle.modified_sym();
                let unmodified_sym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or(keysym);
                if !pressed {
                    // The release half, paired exactly as the physical
                    // path pairs it: a press the compositor intercepted
                    // (a shortcut under lock, or anything while the
                    // picker is up) was recorded in `suppressed_keys`,
                    // so its release is swallowed rather than forwarded
                    // to a client that never saw the press.
                    if take_suppressed(&mut state.suppressed_keys, unmodified_sym) {
                        return FilterResult::Intercept(Some(Action::Swallow));
                    }
                    return FilterResult::Forward;
                }
                // The chooser owns the keyboard while it is up, by the
                // same rule as the physical path: a keystroke that fell
                // through would go to whatever was focused before the
                // share was asked for. Recorded so the release is
                // swallowed too. This precedes the shortcut table, as
                // there.
                if picker_open {
                    state.suppressed_keys.push(unmodified_sym);
                    return FilterResult::Intercept(Some(Action::Swallow));
                }
                match shortcut(modifiers, handle.modified_sym()) {
                    // A VT switch is the session's, even behind a lock. Every
                    // other chord is forwarded rather than acted on, so the
                    // synthetic key reaches the lock screen like a real one.
                    Some(action) if locked && !matches!(&action, Action::SwitchVt(_)) => {
                        FilterResult::Forward
                    }
                    Some(action) => {
                        // Remembered so the release is swallowed too;
                        // a client that saw only the release would think
                        // the key was stuck — the same pairing the
                        // physical path keeps.
                        state.suppressed_keys.push(unmodified_sym);
                        FilterResult::Intercept(Some(action))
                    }
                    None => FilterResult::Forward,
                }
            },
        );
        if let Some(action) = action.flatten() {
            self.handle_action(action);
        }
        // A key injected here changes the seat's modifiers exactly as a typed
        // one does — this is the path the on-screen keyboard's Shift takes —
        // and a remote client watching the same seat has to hear about it.
        self.sync_eis_modifiers();
        self.sync_logo_held();
    }

    /// Tell the shell whether the logo key is held, on the edge.
    ///
    /// The tail of the physical key path (`on_keyboard_event`): after the
    /// key has been processed, or the state read is the one before it. Only
    /// on a change, and only while the bar is on `"auto"` — this runs for
    /// every Shift and Ctrl of ordinary typing, and a message per keystroke
    /// saying Mod4 is still not held would be pure noise. Shared with the
    /// key-release sweeps below, which change the seat's modifiers without
    /// a key ever travelling the physical path: a logo key let go of by a
    /// disconnect or a lock would otherwise stay "held" as far as the bar
    /// is concerned for the rest of the session.
    pub(crate) fn sync_logo_held(&mut self) {
        if self.config.bar.as_deref() != Some("auto") {
            return;
        }
        let logo = self
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.modifier_state().logo)
            .unwrap_or(false);
        if logo != self.logo_held {
            self.logo_held = logo;
            self.notify(&viewport_ipc::Event::Modifiers { logo });
        }
    }

    /// Let go of a key that something else was holding down when it vanished.
    ///
    /// For one caller: a libei client that disconnects mid-chord, see
    /// `crate::libei`. Its presses went through `process_input_event`, so a key
    /// the compositor took for itself is on `suppressed_keys` and a key the
    /// shell was given is held down in the page. Releasing such a key with
    /// `inject_key` would do neither thing — it would forward a release to
    /// whatever has focus now, which never saw the press, and leave the
    /// suppression behind to swallow somebody's real release later.
    ///
    /// So this is the release half of that arm and nothing else: the same
    /// bookkeeping in the same order, with the press half — bindings, the
    /// chooser, the shortcut table — left out because a release cannot start
    /// any of them. What it deliberately does not do is the rest of
    /// `process_input_event`: a client that died is not activity, and waking
    /// the screens for it would light up a desk nobody is at.
    pub fn release_injected_key(&mut self, code: smithay::input::keyboard::Keycode) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::now();
        // The modifiers are read only by a page, so they are only worth
        // computing when there is one; without the web engine they go
        // nowhere, and the placeholder only keeps the key's shape.
        #[cfg(feature = "wpe")]
        let modifiers_now = self.shell_modifiers();
        #[cfg(not(feature = "wpe"))]
        let modifiers_now = 0;
        let mods_before = keyboard.modifier_state();

        let action = keyboard.input::<Option<Action>, _>(
            self,
            code,
            smithay::backend::input::KeyState::Released,
            serial,
            time,
            |state, _modifiers, handle| {
                let keysym = handle.modified_sym();
                // The key is paired with its press by the symbol at level 0,
                // exactly as the physical release pairs it: `modified_sym`
                // changes if a modifier was let go of first, and the press
                // pushed the unmodified one.
                let unmodified_sym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or(keysym);
                let unmodified = unmodified_sym.raw();
                // A hold this press armed ends with it, whichever way the
                // release arrives, and a global shortcut is told the key came
                // up. The timer goes with it: `ViewportState::finish_key_hold`
                // is the tables *and* the armed source.
                state.finish_key_hold(unmodified);
                if !take_suppressed(&mut state.suppressed_keys, unmodified_sym) {
                    // Nobody took the press, so the client that has it now is
                    // the client that saw it: an ordinary release.
                    return FilterResult::Forward;
                }
                // A key the page was given has to be released to it as well,
                // or the page has one held down for ever. The record of the
                // press says whether it was the page's; where focus is now
                // does not.
                if state.input_bookkeeping.release_web_key(unmodified_sym) {
                    FilterResult::Intercept(Some(Action::Web(web_key(
                        handle.raw_code().raw(),
                        keysym.raw(),
                        false,
                        modifiers_now,
                        time.millis(),
                    ))))
                } else {
                    FilterResult::Intercept(Some(Action::Swallow))
                }
            },
        );

        let intercepted = action.is_some();
        if let Some(action) = action.flatten() {
            self.handle_action(action);
        }
        // A shortcut deactivation noticed by the filter is announced here, as
        // `process_input_event` announces it, rather than left queued for a
        // key that will never come.
        self.flush_shortcuts();
        // For the reason the same two lines in `process_input_event` give: an
        // intercepted key is never forwarded, so a modifier that has just been
        // let go of would otherwise stay depressed as far as the focused client
        // is concerned — and this is the case where the key was let go of by
        // nobody, which is exactly when nothing else will correct it.
        if intercepted && keyboard.modifier_state() != mods_before {
            keyboard.advertise_modifier_state(self);
        }
        // The seat's modifiers changed here exactly as they do on the
        // physical path, and the two audiences that path tells — the libei
        // clients composing their own chords, and the shell bar riding on
        // Mod4 — have to hear about a release nobody was present to make.
        // Without the first, a remote Shift let go by a disconnect stays
        // depressed on every remaining socket; without the second, the bar
        // stays up for a logo key nothing is holding any more.
        self.sync_eis_modifiers();
        self.sync_logo_held();
    }

    /// Let go of every key the compositor is holding for a device that is gone.
    ///
    /// A keyboard that disconnects mid-chord — a Bluetooth one that dies with
    /// a `repeating+` volume key held — never sends the releases that end its
    /// holds, and nothing else does either: `finish_key_hold` only ever ran
    /// from a release, so the repeat timer ran its binding for ever, a held
    /// push-to-talk shortcut was never announced deactivated, and the orphaned
    /// `suppressed_keys`/`WEB_KEYS` records later swallowed the release of
    /// some unrelated press of the same symbol — a client left with a stuck
    /// key, the FIXES #11/#26 symptom class arriving by device removal.
    ///
    /// Every key still down goes through `release_injected_key`, the release
    /// half the libei path already runs when a remote client vanishes
    /// mid-chord: the holds finish and announce, the page is told about keys
    /// it was given, a client that saw the press gets the release instead of
    /// an orphan, and the seat's xkb state lets go — a modifier held at the
    /// moment the device died would otherwise stay depressed for the rest of
    /// the session. What that half cannot pair — a keymap swapped under a held
    /// key, so the release looked for a different symbol and found nothing —
    /// is finished here directly, so no table outlives the device.
    pub(crate) fn release_held_keys(&mut self) {
        let pressed: Vec<smithay::input::keyboard::Keycode> = self
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.pressed_keys().into_iter().collect())
            .unwrap_or_default();
        for code in pressed {
            self.release_injected_key(code);
        }

        // The hold tables are keyed by the symbol a press paired with, not by
        // keycode; a release that could not find its key still owes them the
        // end of the hold — and the timer that looked like it was repeating
        // the volume down for ever.
        let mut codes: Vec<u32> = self
            .long_press_pending
            .keys()
            .chain(self.repeating_held.keys())
            .chain(self.shortcuts_held.iter().map(|(code, _)| code))
            .copied()
            .collect();
        codes.sort_unstable();
        codes.dedup();
        for code in codes {
            self.finish_key_hold(code);
        }

        // What the page was given is released to it by the keycode the press
        // sent: the pairing the page does is by keycode, and there is no key
        // handle left to ask.
        #[cfg(feature = "wpe")]
        let modifiers_now = self.shell_modifiers();
        #[cfg(not(feature = "wpe"))]
        let modifiers_now = 0;
        for (sym, keycode) in self.input_bookkeeping.drain_web_keys() {
            self.handle_action(Action::Web(web_key(
                keycode,
                sym,
                false,
                modifiers_now,
                InputTime::now().millis(),
            )));
        }
        // The suppression records exist only to pair the releases that are
        // never coming. Keeping them would swallow a later, unrelated release
        // of the same symbol — a client told a key came up that never went
        // down.
        self.suppressed_keys.clear();

        // The deactivations the sweep queued are announced now, as
        // `release_injected_key` announces its own per key.
        self.flush_shortcuts();

        // As each `release_injected_key` above already did per key, stated
        // once for the sweep as a whole: the modifiers it let go of are
        // news to the libei clients and to the shell's bar, and a sweep
        // that found no keyboard to release through (or whose releases
        // changed nothing `release_injected_key` compared) still owes
        // them the settled state. Both are edge-triggered, so the per-key
        // calls and this one together send at most one message each.
        self.sync_eis_modifiers();
        self.sync_logo_held();
    }

    /// Let go of every pointer button the seat is still holding for a pointer
    /// that is gone.
    ///
    /// The pointer half of `release_held_keys`: a device removed mid-press or
    /// a VT switch takes away the release that would end a drag, the shell's
    /// implicit grab, a `click+`/`drag+` decision or a binding suppression, and
    /// leaves the focused client with the button latched. Each button goes
    /// through `on_pointer_button_at`, the handler its press travelled, so a
    /// drag ends, the shell hears `layout.drag.end`, and only a press that was
    /// ever forwarded gets its release — exactly what a real release does.
    pub(crate) fn release_held_buttons(&mut self) {
        let pressed = self.input_bookkeeping.take_pressed_pointer_buttons();
        for button in pressed {
            self.on_pointer_button_at(button, ButtonState::Released, InputTime::now());
        }
    }

    /// A pointer motion from the control socket rather than from libinput.
    ///
    /// Through `pointer_absolute_to`, so a scripted move is subject to the same
    /// pointer constraints, clamping and drag tracking as a tablet's absolute
    /// one. The three calls this used to make directly skipped them, which
    /// meant a remote-control tool could move the cursor a client had locked
    /// and hand it an absolute position the lock exists to withhold.
    pub fn inject_pointer(&mut self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.pointer_absolute_to((x, y).into(), InputTime::now());
        self.needs_render = true;
        self.cursor_activity();
        self.flush_pointer_refresh();
    }

    /// A pointer button from the control socket rather than from libinput.
    pub fn inject_button(&mut self, button: u32, pressed: bool) {
        // The same floor as the physical button path: a grab installed after
        // the lock must not receive injected clicks either.
        if self.locked {
            self.release_input_grabs();
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pressed && !pointer.is_grabbed() {
            let _ = self.refresh_pointer_focus();
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            let focus = pointer.current_focus();
            let shell = self.shell_client_surface().cloned();
            tracing::debug!(
                "button {button} {} -> focus {:?}, shell surface {:?}, same: {}",
                if pressed { "press" } else { "release" },
                focus
                    .as_ref()
                    .map(smithay::reexports::wayland_server::Resource::id),
                shell
                    .as_ref()
                    .map(smithay::reexports::wayland_server::Resource::id),
                focus
                    .as_ref()
                    .map(|f| Some(f) == shell.as_ref())
                    .unwrap_or(false),
            );
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.note_user_action_serial(serial);
        let time = InputTime::now();
        self.input_bookkeeping.note_pointer_button(button, pressed);
        pointer.button(
            self,
            &smithay::input::pointer::ButtonEvent {
                button,
                state: if pressed {
                    smithay::backend::input::ButtonState::Pressed
                } else {
                    smithay::backend::input::ButtonState::Released
                },
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.cursor_activity();
        self.flush_pointer_refresh();
    }

    /// A wheel turned from the control socket rather than from libinput.
    ///
    /// Notches on both axes at once, because a message names both and a
    /// wheel has two even when only one of them has anything in it. The
    /// conversion is the one a remote-desktop discrete scroll goes through —
    /// `wheel_notches`, beside the portal's own callers — so a scripted notch
    /// and a remote one are the same event by the time a client reads it.
    pub fn inject_scroll(&mut self, dx: i32, dy: i32) {
        let (horizontal, vertical, v120) = crate::screencast::remote::wheel_notches(dx, dy);
        if horizontal == 0.0 && vertical == 0.0 {
            return;
        }
        self.inject_axis(horizontal, vertical, Some(v120), false);
    }

    /// A touch from the control socket rather than from libinput.
    ///
    /// Same path as a real finger: hit-test, focus the window under it, then
    /// `wl_touch`. Slot is the finger index the protocol uses, 0 for the
    /// first. Coordinates are the layout's, not a fraction of the output —
    /// a script already thinks in those.
    pub fn inject_touch_down(&mut self, slot: u32, x: f64, y: f64) {
        self.touch_down_at(inject_touch_slot(slot), (x, y).into(), InputTime::now());
    }

    pub fn inject_touch_motion(&mut self, slot: u32, x: f64, y: f64) {
        self.touch_motion_at(inject_touch_slot(slot), (x, y).into(), InputTime::now());
    }

    pub fn inject_touch_up(&mut self, slot: u32) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.note_user_action_serial(serial);
        touch.up(
            self,
            &smithay::input::touch::UpEvent {
                slot: inject_touch_slot(slot),
                serial,
                time: InputTime::now(),
            },
        );
    }

    pub fn inject_touch_frame(&mut self) {
        if let Some(touch) = self.seat.get_touch() {
            touch.frame(self);
        }
    }

    pub fn inject_touch_cancel(&mut self) {
        if let Some(touch) = self.seat.get_touch() {
            touch.cancel(self);
        }
    }

    /// A mouse that moved by this much, rather than one put somewhere.
    ///
    /// The companion to `inject_pointer`, and not a convenience wrapper around
    /// it: a relative movement is its own event on the wire. A client that has
    /// locked the pointer — a game, a virtual machine — is told nothing about
    /// where the cursor is and reads `zwp_relative_pointer_v1` instead, so a
    /// remote session that only ever sent absolute positions could not turn
    /// such a client's camera at all. That is the same reason the libinput
    /// path sends the relative event first and unconditionally, and this
    /// mirrors it deliberately: what a client sees must not depend on whether
    /// the hand on the mouse is in the room.
    ///
    /// Clamped to the monitors, and held inside a confinement region if the
    /// client under the cursor nominated one, exactly as a real mouse is.
    pub fn inject_pointer_relative(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let from = pointer.current_location();
        let under = self.surface_under(from);
        let (locked, confine_to) = self.pointer_constraint(&pointer, under.as_ref(), from);

        let delta = (dx, dy).into();
        self.note_pointer_motion(from, delta, locked, confine_to.as_ref(), under.is_some());
        let time = InputTime::now();
        pointer.relative_motion(
            self,
            under.clone(),
            &smithay::input::pointer::RelativeMotionEvent {
                delta,
                // Nothing accelerated it — an injected movement is already the
                // distance that was meant — so the raw delta is also the
                // unaccelerated one.
                delta_unaccel: delta,
                time,
            },
        );
        if locked {
            // The cursor does not move, which is the whole of what a lock
            // asks for. The relative event above is what the client reads.
            pointer.frame(self);
            return;
        }

        self.move_pointer(from, delta, confine_to.as_ref(), time);
        self.cursor_activity();
        self.flush_pointer_refresh();
    }

    /// A scroll, smooth or in wheel notches.
    ///
    /// `v120` is what tells the two apart all the way down to the client: a
    /// wheel reports whole detents of 120 and a touchpad reports a distance,
    /// and a client uses the difference to decide whether to animate. Passing
    /// the notch count rather than deriving it from the distance is what keeps
    /// a remote wheel feeling like a wheel — dividing 15 pixels back into
    /// eighths of a detent is arithmetic that never quite comes out.
    ///
    /// `finish` is the touchpad's other half: two fingers leaving the surface
    /// is what stops a client's kinetic scroll, and without it a remote
    /// gesture coasts forever.
    ///
    /// The shell is offered the scroll first when the cursor is over it, for
    /// the same reason the libinput path does: the bar, the notification list
    /// and a chooser longer than the screen all scroll, and they are not
    /// surfaces anything else would route to.
    pub fn inject_axis(
        &mut self,
        horizontal: f64,
        vertical: f64,
        v120: Option<(i32, i32)>,
        finish: bool,
    ) {
        if !horizontal.is_finite() || !vertical.is_finite() {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let time = InputTime::now();
        // A wheel when the caller counted notches, a touchpad-like continuous
        // source otherwise. Not `Finger`, which promises that a real finger is
        // on a real touchpad and that a stop event will follow when it lifts;
        // `Continuous` is the source for a scroll that comes from somewhere
        // else, which is exactly what this is.
        let source = if v120.is_some() {
            AxisSource::Wheel
        } else {
            AxisSource::Continuous
        };
        let mut frame = AxisFrame::new(time).source(source);
        if horizontal != 0.0 {
            frame = frame.value(Axis::Horizontal, horizontal);
        }
        if vertical != 0.0 {
            frame = frame.value(Axis::Vertical, vertical);
        }
        if let Some((horizontal_120, vertical_120)) = v120 {
            if horizontal_120 != 0 {
                frame = frame.v120(Axis::Horizontal, horizontal_120);
            }
            if vertical_120 != 0 {
                frame = frame.v120(Axis::Vertical, vertical_120);
            }
        }
        if finish {
            frame = frame.stop(Axis::Horizontal).stop(Axis::Vertical);
        }

        // Only the in-process backend has a page to scroll: elsewhere
        // `shell_is_up` is false and `shell_pointer_axis` has no body, so the
        // hit test is compiled out rather than walking the window stack for an
        // answer nothing reads. In the build that does have a page,
        // `shell_is_up` runs first so the test only happens when a page could
        // actually receive the scroll.
        //
        // While locked, neither leg fires unless the lock is the shell's
        // own and it is drawing: `surface_under` returns `None` under an
        // external locker, and forwarding on that alone sent scrolls to the
        // shell page behind the locker (and to whatever pointer focus a
        // stale focus still named). The physical axis path gates the shell
        // leg the same way; here both legs take the gate.
        let shell_may_receive =
            !self.locked || (self.lock_owned_by_shell && self.lock_screen_is_drawing());
        if !shell_may_receive {
            return;
        }
        let under = self.surface_under(pointer.current_location());
        #[cfg(feature = "wpe")]
        {
            let at = pointer.current_location();
            if self.shell_is_up() && under.is_none() {
                // The shell reads this as "precise": a scroll worth animating
                // rather than one to step a page at a time. That is a property
                // of being continuous, not of being a finger — a remote
                // touchpad scroll was reaching the page claiming every tick
                // was a detent.
                self.shell_pointer_axis(
                    at,
                    horizontal,
                    vertical,
                    source == AxisSource::Continuous,
                    time.millis(),
                );
            }
        }
        let _ = under;
        pointer.axis(self, frame);
        pointer.frame(self);
        self.cursor_activity();
    }

    /// A key named by what it types rather than by where it is.
    ///
    /// An application that has only a character to send — a remote session
    /// relaying what somebody typed on a different keyboard, an on-screen
    /// keyboard whose buttons are letters — has no keycode to give, and the
    /// keycode is what the protocol carries. So one is looked up in the keymap
    /// the seat is actually using, at any shift level of the active layout,
    /// and the key is pressed as if it were that one.
    ///
    /// That is a real approximation and worth naming. Sending the keycode for
    /// `a` while Shift is held types `A`, because the client applies its own
    /// modifiers to the code it is given — this end cannot press a keysym, only
    /// a key. Doing it properly means swapping the keymap for a synthetic one
    /// per character, which is what a virtual keyboard client does and what an
    /// on-screen keyboard should do when it needs a character the layout does
    /// not have.
    ///
    /// Answers with whether the keymap had one, so a caller can say so rather
    /// than leaving a key that silently did nothing.
    pub fn inject_keysym(&mut self, keysym: u32, pressed: bool) -> bool {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let keysym = smithay::input::keyboard::Keysym::new(keysym);
        let Some(keycode) = keyboard.keycode_for_keysym(keysym) else {
            tracing::debug!(
                "no key in this layout produces {}",
                smithay::input::keyboard::xkb::keysym_get_name(keysym)
            );
            return false;
        };
        // Back to evdev's numbering, which is what `inject_key` takes and what
        // libinput reports: xkb's keycodes are offset by eight from it, and
        // this is the one place the offset has to be undone rather than
        // applied.
        self.inject_key(keycode.raw().saturating_sub(8), pressed);
        true
    }

    // Why the on-screen keyboard types by pressing keys rather than by
    // committing text.
    //
    // `zwp_text_input_v3` plus `zwp_input_method_v2` is the protocol built
    // for exactly this — a client asks for text input, something on the
    // compositor's side supplies characters, and `commit_string` hands them
    // over as real text rather than as a simulated keystroke. This
    // compositor even has the escape hatch a fork of smithay added for it:
    // `TextInputHandle::set_compositor_input_method`, switched on
    // permanently in `state.rs`, makes the seat's text-input machinery run
    // with no real IME bound at all.
    //
    // It is not used to type. Two things ruled it out, and both are about
    // coverage rather than difficulty. First, `commit_string` only reaches a
    // client that has bound `zwp_text_input_v3` *and* called `enable` on it
    // — every toolkit does for a real text field, but a terminal emulator
    // does not, and a login prompt or a game's own text box often does not
    // either, so a keyboard that only worked through that path would go
    // silent on exactly the applications a touch-only desk most needs it
    // for. Second, `commit_string` only carries literal text: Backspace,
    // Enter, Tab and the arrows are not characters, and an application
    // reading them as one rather than as the editing command they are would
    // be a keyboard that types "backspace" instead of erasing.
    //
    // `inject_keysym` has neither limit — it presses a key, which is what
    // every client with a keyboard already knows what to do with — and its
    // own doc comment already named this as the intended caller before this
    // keyboard existed. So `osk.key` is handed straight to it in `apply.rs`,
    // and the input-method escape hatch stays switched on for exactly one
    // job: letting `sync_osk_wanted`, below, see a text-input's `enable` at
    // all. See that request's doc comment in `viewport-ipc` for how Shift
    // and Caps Lock are made to work over a path that can only press keys.
    //
    /// Tell the shell whether the client with keyboard focus currently has an
    /// enabled text-input, so an on-screen keyboard can raise and lower
    /// itself without a binding to press.
    ///
    /// `zwp_text_input_v3`'s `enable`/`disable` are the client's own way of
    /// asking, and the callback for them — `TextInputActivation`, implemented
    /// above — runs at the commit that applies them; this read is what both
    /// the callback and the poll sites run. The polls stay because a focus
    /// change into a field that was already enabled is not an activation, and
    /// because they cost nothing when nothing changed. What there was before
    /// the callback is worth saying, though: a real `zwp_input_method_v2`
    /// client is expected to notice by receiving `activate`/`deactivate`, and
    /// this compositor is not one, so `TextInputHandle::with_active_text_input`
    /// is the reading either way — accurate the instant it is asked but
    /// saying nothing on its own. The places it is read from are the ones
    /// that run close to "the focused client just told the compositor
    /// something": every
    /// `wl_surface.commit`, because `enable` only takes effect on the
    /// text-input's own commit and a client asking for a keyboard tends to
    /// repaint soon after — a cursor starting to blink, if nothing else — and
    /// every keyboard focus change, which catches a field that was already
    /// enabled before its window had focus. Between the two, the delay a
    /// person actually experiences is not the kind anybody notices; a
    /// dedicated callback would close the small remaining gap and was not
    /// worth adding to a vendored fork for it.
    ///
    /// Notifies only on the edge — see `osk_wanted`'s own doc comment in
    /// `state.rs` for why sending on every check would be worse than the gap
    /// this leaves.
    ///
    /// What "wanted" means is gated by `osk_mode`, config's `osk` key. Under
    /// `OskMode::Manual` and `OskMode::Off` a text-input enabling is never
    /// enough on its own — the keyboard only comes up if somebody reaches
    /// for the chord, which this function has no part in — so `wanted` is
    /// forced false before it ever reaches `osk_wanted` or a notification.
    /// Under `OskMode::Auto` it is further gated on `osk_touch_seen`: raising
    /// the keyboard for every enabled text-input regardless of hardware is
    /// right for a tablet, where the desk has no other way to type, and
    /// wrong for the desk that has a keyboard and a mouse and nothing
    /// touch-capable at all, where it is only ever in the way. See that
    /// field's own doc comment in `state.rs` for why it is sticky rather than
    /// a live reading of the seat.
    pub fn sync_osk_wanted(&mut self) {
        use smithay::wayland::text_input::TextInputSeat as _;

        let mut wanted = false;
        self.seat
            .text_input()
            .with_active_text_input(|_text_input, _surface| wanted = true);

        wanted = match self.osk_mode {
            crate::config::OskMode::Auto => wanted && self.osk_touch_seen,
            crate::config::OskMode::Manual | crate::config::OskMode::Off => false,
        };

        if wanted == self.osk_wanted {
            return;
        }
        self.osk_wanted = wanted;
        self.notify(&viewport_ipc::Event::OskWanted { wanted });
    }

    /// One input event from a remote-desktop session.
    ///
    /// The dispatcher, and nothing more: every arm is a call to one of the
    /// helpers above, which are the same ones the control socket drives and
    /// the same ones an on-screen keyboard will. Whether this session was
    /// allowed to send the event was settled on the bus thread against the
    /// grant the user gave — see `screencast::remote` — so what is left here
    /// is only where on the desk it lands.
    pub fn inject_remote(&mut self, injection: crate::screencast::remote::Injection) {
        use crate::screencast::remote::Injection;

        match injection {
            Injection::PointerMotion { dx, dy } => self.inject_pointer_relative(dx, dy),
            Injection::PointerMotionAbsolute { stream, x, y } => {
                // Nothing at all when the node names no stream, rather than a
                // click at the origin: the application is pointing at a
                // picture this compositor is not sending, and the top left
                // corner of the desk is not a better guess than none.
                match self.remote_point(stream, x, y) {
                    Some(at) => self.inject_pointer(at.x, at.y),
                    None => tracing::debug!(
                        "remote desktop: a pointer position in stream {stream}, which is not one \
                         of ours"
                    ),
                }
            }
            Injection::PointerButton { button, pressed } => {
                // The full button path, like libei: a remote click focuses
                // the window under the pointer, runs bindings and gestures
                // and reaches the shell page. `inject_button` stays the
                // narrower control-socket path scripts rely on.
                if self.locked {
                    self.release_input_grabs();
                }
                let state = if pressed {
                    smithay::backend::input::ButtonState::Pressed
                } else {
                    smithay::backend::input::ButtonState::Released
                };
                self.on_pointer_button_at(button, state, InputTime::now());
                self.cursor_activity();
                self.flush_pointer_refresh();
            }
            Injection::PointerAxis { dx, dy, finish } => self.inject_axis(dx, dy, None, finish),
            Injection::PointerAxisDiscrete { axis, steps } => {
                let (horizontal, vertical) = crate::screencast::remote::discrete_axis(axis, steps);
                let notches = crate::screencast::remote::discrete_v120(steps);
                let v120 = match (horizontal != 0.0, vertical != 0.0) {
                    (true, _) => (notches, 0),
                    (_, true) => (0, notches),
                    // An axis this end does not know, which `discrete_axis`
                    // has already turned into no movement. Dropped rather than
                    // sent as an empty frame.
                    _ => return,
                };
                self.inject_axis(horizontal, vertical, Some(v120), false);
            }
            Injection::KeyboardKeycode { keycode, pressed } => match u32::try_from(keycode) {
                Ok(keycode) => {
                    // evdev codes are offset by 8 from xkb's, exactly as
                    // `inject_key` converts them; then the full key path.
                    let code = smithay::input::keyboard::Keycode::new(keycode.saturating_add(8));
                    let state = if pressed {
                        smithay::backend::input::KeyState::Pressed
                    } else {
                        smithay::backend::input::KeyState::Released
                    };
                    self.on_keyboard_key(code, state, InputTime::now());
                }
                Err(_) => tracing::debug!("remote desktop: ignoring keycode {keycode}"),
            },
            Injection::KeyboardKeysym { keysym, pressed } => match u32::try_from(keysym) {
                Ok(keysym) => {
                    let Some(keyboard) = self.seat.get_keyboard() else {
                        return;
                    };
                    let keysym = smithay::input::keyboard::Keysym::new(keysym);
                    let Some(code) = keyboard.keycode_for_keysym(keysym) else {
                        tracing::debug!(
                            "remote desktop: no key in this layout produces {}",
                            smithay::input::keyboard::xkb::keysym_get_name(keysym)
                        );
                        return;
                    };
                    let state = if pressed {
                        smithay::backend::input::KeyState::Pressed
                    } else {
                        smithay::backend::input::KeyState::Released
                    };
                    self.on_keyboard_key(code, state, InputTime::now());
                }
                Err(_) => tracing::debug!("remote desktop: ignoring keysym {keysym}"),
            },
            Injection::TouchDown { stream, slot, x, y } => {
                if let Some(at) = self.remote_point(stream, x, y) {
                    self.inject_touch_down(slot, at.x, at.y);
                    // One finger per event on this interface, so each one is
                    // its own frame. A client that never receives a frame
                    // never acts on the touch at all.
                    self.inject_touch_frame();
                }
            }
            Injection::TouchMotion { stream, slot, x, y } => {
                if let Some(at) = self.remote_point(stream, x, y) {
                    self.inject_touch_motion(slot, at.x, at.y);
                    self.inject_touch_frame();
                }
            }
            Injection::TouchUp { slot } => {
                self.inject_touch_up(slot);
                self.inject_touch_frame();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_touch_slots_are_named_fingers() {
        // A script says 0, 1, 2. Those have to be the same slots a real
        // two-finger gesture uses, or a scripted pinch is two unknown fingers
        // a client never tracks.
        assert_eq!(
            inject_touch_slot(0),
            smithay::backend::input::TouchSlot::from(Some(0))
        );
        assert_eq!(
            inject_touch_slot(1),
            smithay::backend::input::TouchSlot::from(Some(1))
        );
    }

    /// RemoteDesktop `Notify*` input travels the full seat paths, like libei:
    /// a click focuses the window under the pointer and a key can fire a
    /// binding. `inject_button`/`inject_key` keep their narrower control-socket
    /// semantics for scripts.
    mod remote_routing {
        use crate::handlers::test_client::Harness;
        use crate::screencast::remote::Injection;

        fn place(h: &mut Harness, id: u32, x: i32) {
            h.state.handle_request(viewport_ipc::Request::ViewLayout(
                viewport_ipc::request::ViewLayout {
                    id,
                    box_: viewport_ipc::geometry::PartialBox {
                        x: Some(x),
                        y: Some(0),
                        width: Some(400),
                        height: Some(300),
                    },
                    scale: None,
                    clip: None,
                    frame: None,
                    floating: false,
                    square: false,
                },
            ));
        }

        #[test]
        fn a_remote_click_focuses_the_window_under_the_pointer() {
            let mut h = Harness::new("remote-click");
            let (a, ..) = h.create_and_map(400, 300, "remote-a");
            let (b, ..) = h.create_and_map(400, 300, "remote-b");
            place(&mut h, a, 0);
            place(&mut h, b, 400);
            h.pump();
            h.state
                .handle_request(viewport_ipc::Request::ViewFocus { id: a });
            h.pump();
            assert_eq!(h.state.focused, a);

            h.state.inject_pointer(600.0, 150.0);
            h.pump();
            h.state.inject_remote(Injection::PointerButton {
                button: 0x110,
                pressed: true,
            });
            h.state.inject_remote(Injection::PointerButton {
                button: 0x110,
                pressed: false,
            });
            h.pump();

            assert_eq!(
                h.state.focused, b,
                "a remote click must take keyboard focus like a physical one"
            );
        }

        #[test]
        fn a_remote_key_fires_a_binding() {
            let mut h = Harness::new("remote-binding");
            let binding = crate::binding::parse("q=mode resize").expect("binding");
            h.state.bindings.push(binding);

            // evdev 16 is KEY_Q; `on_keyboard_key` takes the xkb code, which
            // is evdev plus eight.
            h.state.inject_remote(Injection::KeyboardKeycode {
                keycode: 16,
                pressed: true,
            });
            h.pump();

            assert_eq!(
                h.state.binding_mode, "resize",
                "a remote key must run the binding table like a physical one"
            );
        }
    }

    mod locked_grabs {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        use smithay::input::pointer::{
            ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData,
            MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
        };
        use smithay::input::touch::{
            DownEvent, GrabStartData as TouchGrabStartData, MotionEvent as TouchMotionEvent,
            OrientationEvent, ShapeEvent, TouchGrab, TouchInnerHandle, UpEvent,
        };
        use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
        use smithay::utils::{Logical, Point};

        use super::*;
        use crate::handlers::test_client::Harness;

        struct RecordingPointerGrab {
            start: PointerGrabStartData<ViewportState>,
            saw_button: Arc<AtomicBool>,
            unset: Arc<AtomicBool>,
        }

        impl PointerGrab<ViewportState> for RecordingPointerGrab {
            fn motion(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _focus: Option<(WlSurface, Point<f64, Logical>)>,
                _event: &MotionEvent,
            ) {
            }
            fn relative_motion(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _focus: Option<(WlSurface, Point<f64, Logical>)>,
                _event: &RelativeMotionEvent,
            ) {
            }
            fn button(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &ButtonEvent,
            ) {
                self.saw_button.store(true, Ordering::SeqCst);
            }
            fn axis(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _details: AxisFrame,
            ) {
            }
            fn frame(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
            ) {
            }
            fn gesture_swipe_begin(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GestureSwipeBeginEvent,
            ) {
            }
            fn gesture_swipe_update(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GestureSwipeUpdateEvent,
            ) {
            }
            fn gesture_swipe_end(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GestureSwipeEndEvent,
            ) {
            }
            fn gesture_pinch_begin(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GesturePinchBeginEvent,
            ) {
            }
            fn gesture_pinch_update(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GesturePinchUpdateEvent,
            ) {
            }
            fn gesture_pinch_end(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GesturePinchEndEvent,
            ) {
            }
            fn gesture_hold_begin(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GestureHoldBeginEvent,
            ) {
            }
            fn gesture_hold_end(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut PointerInnerHandle<'_, ViewportState>,
                _event: &GestureHoldEndEvent,
            ) {
            }
            fn start_data(&self) -> &PointerGrabStartData<ViewportState> {
                &self.start
            }
            fn unset(&mut self, _data: &mut ViewportState) {
                self.unset.store(true, Ordering::SeqCst);
            }
        }

        struct RecordingTouchGrab {
            start: TouchGrabStartData<ViewportState>,
            saw_down: Arc<AtomicBool>,
            saw_motion: Arc<AtomicBool>,
            unset: Arc<AtomicBool>,
        }

        impl TouchGrab<ViewportState> for RecordingTouchGrab {
            fn down(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut TouchInnerHandle<'_, ViewportState>,
                _focus: Option<(WlSurface, Point<f64, Logical>)>,
                _event: &DownEvent,
            ) {
                self.saw_down.store(true, Ordering::SeqCst);
            }
            fn up(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut TouchInnerHandle<'_, ViewportState>,
                _event: &UpEvent,
            ) {
            }
            fn motion(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut TouchInnerHandle<'_, ViewportState>,
                _focus: Option<(WlSurface, Point<f64, Logical>)>,
                _event: &TouchMotionEvent,
            ) {
                self.saw_motion.store(true, Ordering::SeqCst);
            }
            fn frame(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut TouchInnerHandle<'_, ViewportState>,
            ) {
            }
            fn cancel(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut TouchInnerHandle<'_, ViewportState>,
            ) {
            }
            fn shape(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut TouchInnerHandle<'_, ViewportState>,
                _event: &ShapeEvent,
            ) {
            }
            fn orientation(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut TouchInnerHandle<'_, ViewportState>,
                _event: &OrientationEvent,
            ) {
            }
            fn start_data(&self) -> &TouchGrabStartData<ViewportState> {
                &self.start
            }
            fn unset(&mut self, _data: &mut ViewportState) {
                self.unset.store(true, Ordering::SeqCst);
            }
        }

        fn install_touch_grab(
            h: &mut Harness,
        ) -> (Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicBool>) {
            let touch = h.state.seat.get_touch().expect("touch");
            let saw_down = Arc::new(AtomicBool::new(false));
            let saw_motion = Arc::new(AtomicBool::new(false));
            let unset = Arc::new(AtomicBool::new(false));
            touch.set_grab(
                &mut h.state,
                RecordingTouchGrab {
                    start: TouchGrabStartData {
                        focus: None,
                        slot: inject_touch_slot(0),
                        location: (0.0, 0.0).into(),
                    },
                    saw_down: saw_down.clone(),
                    saw_motion: saw_motion.clone(),
                    unset: unset.clone(),
                },
                SERIAL_COUNTER.next_serial(),
            );
            (saw_down, saw_motion, unset)
        }

        #[test]
        fn inject_button_releases_grabs_when_locked() {
            let mut h = Harness::new("inject-btn-locked");
            let pointer = h.state.seat.get_pointer().expect("pointer");
            let saw_button = Arc::new(AtomicBool::new(false));
            let unset = Arc::new(AtomicBool::new(false));
            pointer.set_grab(
                &mut h.state,
                RecordingPointerGrab {
                    start: PointerGrabStartData {
                        focus: None,
                        button: 0x110,
                        location: (0.0, 0.0).into(),
                    },
                    saw_button: saw_button.clone(),
                    unset: unset.clone(),
                },
                SERIAL_COUNTER.next_serial(),
                Focus::Clear,
            );

            h.state.locked = true;
            h.state.inject_button(0x110, true);

            assert!(
                unset.load(Ordering::SeqCst),
                "pointer grab must be released on locked inject_button"
            );
            assert!(
                !saw_button.load(Ordering::SeqCst),
                "locked inject_button must not hit a lingering grab"
            );
        }

        #[test]
        fn inject_touch_down_releases_grabs_when_locked() {
            let mut h = Harness::new("inject-td-locked");
            let (saw_down, _saw_motion, unset) = install_touch_grab(&mut h);

            h.state.locked = true;
            h.state.inject_touch_down(0, 10.0, 10.0);

            assert!(
                unset.load(Ordering::SeqCst),
                "touch grab must be released on locked inject_touch_down"
            );
            assert!(
                !saw_down.load(Ordering::SeqCst),
                "locked inject_touch_down must not hit a lingering grab"
            );
        }

        #[test]
        fn inject_touch_motion_releases_grabs_when_locked() {
            let mut h = Harness::new("inject-tm-locked");
            let (_saw_down, saw_motion, unset) = install_touch_grab(&mut h);

            h.state.locked = true;
            h.state.inject_touch_motion(0, 20.0, 20.0);

            assert!(
                unset.load(Ordering::SeqCst),
                "touch grab must be released on locked inject_touch_motion"
            );
            assert!(
                !saw_motion.load(Ordering::SeqCst),
                "locked inject_touch_motion must not hit a lingering grab"
            );
        }
    }
}
