// SPDX-License-Identifier: GPL-3.0-or-later
//
// Input routing. Ports the parts of src/input.c that step 2 needs.
//
// Adapted from smithay's MIT-licensed `smallvil` example.
//
// Hit-testing falls out of the layering rather than being computed: whatever
// `surface_under` returns is the client under the pointer, and nothing there
// means the pointer is over the shell. That is why "the click went to the
// titlebar" versus "the click went to the app" needs no geometry bookkeeping
// and cannot go stale mid-animation.

mod constraints;
mod gestures;
mod inject;
mod spawn;
mod tablet_touch;

pub(crate) use constraints::constraint_region_allows;
pub use constraints::RememberedConfinement;
pub use gestures::{parse_gesture, GestureBinding, GestureState, HoldArm, HOLD_DRAG_DEFAULT_MS};
pub use spawn::spawn_with_env;

use smithay::backend::input::{
    Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent, InputTime, KeyboardKeyEvent,
    PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
};
use smithay::input::keyboard::{keysyms, FilterResult, Keysym, ModifiersState};
use smithay::input::pointer::{AxisFrame, ButtonEvent};
use smithay::input::tablet::{TabletDescriptor, TabletSeatTrait as _};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};

use crate::state::ViewportState;
use crate::views::NO_VIEW;

/// The two buttons a drag can start with, as libinput numbers them.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

/// How long a `long_press+` chord must be held before it fires.
///
/// Half a second, which is long enough not to fire on a normal keypress and
/// short enough that holding a key to reach it does not feel like waiting.
/// Not configurable: the useful range is narrow, and a second setting that
/// changes what a chord means is one more thing to get wrong.
const LONG_PRESS: std::time::Duration = std::time::Duration::from_millis(500);

/// A chord the compositor keeps for itself.
///
/// Deliberately tiny. Everything else a compositor binds belongs to the shell,
/// which sends `bind.add` — but these two cannot, because they have to work
/// when the shell is broken or absent. Without them a compositor on a real
/// TTY is inescapable: VT switching needs the compositor to act on the chord,
/// and there is otherwise no way to stop it from the machine it is running on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Ctrl+Alt+F1 through F12.
    SwitchVt(i32),
    /// Ctrl+Alt+Backspace.
    Quit,
    /// Ctrl+Alt+G, the same as a virtual machine's ungrab.
    ToggleCapture,
    /// The release half of an intercepted chord.
    Swallow,
    /// A binding fired.
    Bound(crate::binding::Action),
    /// A key aimed at the screen-share chooser, which is drawn by the shell
    /// and steered from here.
    Pick(Pick),
    /// A key for the shell's page: nothing else holds the keyboard.
    Web(WebKey),
}

/// A key on its way to the shell, in the terms WPE wants it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebKey {
    /// An X11-style keycode — evdev's, offset by eight — which is what WPE
    /// expects and what the C build sent (`src/input.c:963`).
    pub keycode: u32,
    pub keysym: u32,
    pub pressed: bool,
    pub modifiers: u32,
    pub time: u32,
}

/// A key on its way to the shell, from the terms the key handle speaks.
///
/// `keycode` is `handle.raw_code().raw()` **verbatim** at every construction
/// site: smithay's `KeysymHandle::raw_code()` is already in the X keycode
/// system — its own doc says "shifted by 8", and the libinput backend builds
/// it as `key() + 8` from evdev's number, which is the offset
/// [`WebKey::keycode`] documents. Adding it again here (what this replaced)
/// handed the page evdev plus *sixteen*: every key named the wrong physical
/// key, and the keysym beside it being right hid that. It was also an
/// unchecked `+ 8` on a `u32`, which overflowed — panicking a debug build,
/// wrapping to keycode 7 in a release one — for the `u32::MAX` keycode the
/// control socket's `input.key` carries through `inject_key`'s deliberate
/// `saturating_add(8)`.
fn web_key(keycode: u32, keysym: u32, pressed: bool, modifiers: u32, time: u32) -> WebKey {
    WebKey {
        keycode,
        keysym,
        pressed,
        modifiers,
        time,
    }
}

/// What a key does while the chooser is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Move the highlight by one, up or down the list.
    Step(i8),
    Confirm,
    Cancel,
}

/// Match a key against the compositor's own chords.
///
/// xkb turns Ctrl+Alt+Fn into an `XF86Switch_VT_n` keysym on its own, so the
/// modifiers do not have to be checked for that one — the keysym only exists
/// because they were held.
fn shortcut(modifiers: &ModifiersState, keysym: Keysym) -> Option<Action> {
    let raw = keysym.raw();

    if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw) {
        return Some(Action::SwitchVt(
            (raw - keysyms::KEY_XF86Switch_VT_1 + 1) as i32,
        ));
    }

    if modifiers.ctrl && modifiers.alt && raw == keysyms::KEY_BackSpace {
        return Some(Action::Quit);
    }

    // The ungrab chord, the one QEMU and virt-manager use. Nested, this hands
    // the host back its own shortcuts and takes them again; on real hardware
    // there is no host and nothing to hand anything to.
    if modifiers.ctrl && modifiers.alt && (raw == keysyms::KEY_g || raw == keysyms::KEY_G) {
        return Some(Action::ToggleCapture);
    }

    None
}

/// What a button event means to a window drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragEffect {
    /// No drag is running: the event is the button handler's own, and a press
    /// may start one.
    Free,
    /// The button that started the drag came up. The drag is over.
    End,
    /// A button belonging to a drag already running. It goes no further —
    /// neither to the client under the pointer, which is being moved rather
    /// than clicked, nor back into the drag-start path, which would turn a
    /// move into a resize under the hand that was moving it.
    Swallow,
}

/// Which of those a button event is.
///
/// `held` is the button the running drag was started with, if there is one.
/// Split out from the handler because it is the whole of the state machine and
/// the handler around it needs a compositor to run.
fn drag_effect(held: Option<u32>, button: u32, pressed: bool) -> DragEffect {
    match held {
        None => DragEffect::Free,
        Some(held) if !pressed && held == button => DragEffect::End,
        Some(_) => DragEffect::Swallow,
    }
}

/// A button the shell took an implicit grab for.
///
/// The press position is kept with the button rather than read again on the
/// release, because the release belongs to the page that saw the press go
/// down. On a desk with more than one page the pointer may have crossed onto
/// another monitor — or between two pages — by the time it comes up, and the
/// current position would hand the release to a page that never saw the press
/// (or to none at all), leaving the pressed page's button latched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShellGrab {
    pub button: u32,
    /// Where the pointer was when the press arrived.
    pub press: Point<f64, Logical>,
}

/// The grab this button holds, if it holds one.
///
/// By button, not "is any button grabbed": another button held over the shell
/// says nothing about this one, and answering by the list's emptiness sent
/// every release that arrived while one was held to the shell.
fn shell_grab(grabs: &[ShellGrab], button: u32) -> Option<ShellGrab> {
    grabs.iter().find(|grab| grab.button == button).copied()
}

/// Close the per-button records a release that never reaches the ordinary
/// release path would otherwise outlive.
///
/// A running drag swallows every button that is not its own, release included.
/// The shell grab, the `click+`/`drag+` decision and the suppressed-press
/// record are all opened by the press and closed by the release, so a release
/// that returns before them leaves a stale entry each — and then some later,
/// ordinary press of that button has its release taken by a decision nobody is
/// waiting for any more.
fn discard_button_records(
    pending_click: &mut std::collections::HashMap<
        u32,
        (crate::binding::Action, Point<f64, Logical>, bool),
    >,
    shell_grabbed_buttons: &mut Vec<ShellGrab>,
    bookkeeping: &mut InputBookkeeping,
    button: u32,
) {
    pending_click.remove(&button);
    shell_grabbed_buttons.retain(|grab| grab.button != button);
    bookkeeping.release_suppressed(button);
}

/// Per-instance compositor input bookkeeping (button suppression, web-key
/// release pairing, and cached per-device scroll settings) stored directly on
/// [`ViewportState`] rather than process-global thread locals.
#[derive(Default)]
pub(crate) struct InputBookkeeping {
    suppressed_buttons: Vec<u32>,
    /// Buttons whose press reached Smithay's pointer (a mirror of the
    /// `PointerHandle`'s own pressed-button list, which Smithay does not
    /// expose). A device or VT switch going away sweeps these.
    pressed_pointer_buttons: Vec<u32>,
    web_keys: Vec<(u32, u32)>,
    scroll_settings: std::collections::HashMap<String, CachedScrollSettings>,
    scroll_config_hash: Option<u64>,
}

impl InputBookkeeping {
    /// Remember that this button's press was consumed by a binding.
    fn suppress_button(&mut self, button: u32) {
        if !self.suppressed_buttons.contains(&button) {
            self.suppressed_buttons.push(button);
        }
    }

    /// Mirror the pointer's own pressed-button list, at the points where a
    /// button event is handed to Smithay's pointer.
    fn note_pointer_button(&mut self, button: u32, pressed: bool) {
        if pressed {
            if !self.pressed_pointer_buttons.contains(&button) {
                self.pressed_pointer_buttons.push(button);
            }
        } else {
            self.pressed_pointer_buttons.retain(|held| *held != button);
        }
    }

    /// Every button still down on the pointer, taken out for a disconnect
    /// sweep so each release is answered once.
    pub(crate) fn take_pressed_pointer_buttons(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.pressed_pointer_buttons)
    }

    /// Whether this release belongs to a press a binding consumed, forgetting it
    /// if so — one release per press, as a second one is a button that went
    /// down again somewhere this did not see.
    fn release_suppressed(&mut self, button: u32) -> bool {
        match self
            .suppressed_buttons
            .iter()
            .position(|held| *held == button)
        {
            Some(at) => {
                self.suppressed_buttons.remove(at);
                true
            }
            None => false,
        }
    }

    /// Forget every press a binding took, for a pointer that vanished before its
    /// release.
    pub(crate) fn clear_suppressed_buttons(&mut self) {
        self.suppressed_buttons.clear();
    }

    /// Remember that this key's press went to the page. The unmodified symbol
    /// is paired by press/release; `keycode` is sent verbatim on disconnect.
    fn remember_web_key(&mut self, sym: Keysym, keycode: u32) {
        if !self.web_keys.iter().any(|(held, _)| *held == sym.raw()) {
            self.web_keys.push((sym.raw(), keycode));
        }
    }

    /// Whether this key's press went to the page, forgetting it if so.
    pub(super) fn release_web_key(&mut self, sym: Keysym) -> bool {
        match self
            .web_keys
            .iter()
            .position(|(held, _)| *held == sym.raw())
        {
            Some(at) => {
                self.web_keys.remove(at);
                true
            }
            None => false,
        }
    }

    /// Every key the page is still holding, taken out of the record for a
    /// vanished-keyboard sweep.
    pub(super) fn drain_web_keys(&mut self) -> Vec<(u32, u32)> {
        std::mem::take(&mut self.web_keys)
    }

    /// Drop the cached scroll config fingerprint so the next axis event hashes
    /// updated config values.
    pub(crate) fn invalidate_config(&mut self) {
        self.scroll_config_hash = None;
    }

    fn remove_scroll_device(&mut self, id: &str) {
        self.scroll_settings.remove(id);
    }
}

/// Whether a press starts one of the compositor's own pointer gestures —
/// Mod4 and a button to move, resize or pan.
///
/// `on_overlay` is the part worth naming. Everything the shell draws in front
/// of the windows and asks to be clicked — the bar it floats under `auto`, a
/// notification, the screen-share chooser — is a thing to click and not a
/// handle for a gesture, and the gesture has to be declined *before* the
/// question of what is underneath. The old guard only declined the drag of a
/// window found under the pointer, so a press over the bar with no window
/// beneath fell through to the pan, was swallowed by it, and never reached the
/// page. Under `auto` that is every click the bar can ever get, because the
/// bar is on screen only while Mod4 is held.
///
/// Split out from the handler for the same reason `drag_effect` is: the rule
/// is small and the handler around it needs a compositor to run.
fn starts_gesture(pressed: bool, grabbed: bool, on_overlay: bool, logo: bool, button: u32) -> bool {
    pressed && !grabbed && !on_overlay && logo && matches!(button, BTN_LEFT | BTN_RIGHT)
}

/// Which edges of a window a resize drag takes hold of, from where the press
/// landed inside it.
///
/// By half rather than by a border strip: the whole window is the handle —
/// Mod4 and the right button, with no edge to aim at — so every point in it
/// has to name a corner, and the nearest one is the only answer that does not
/// leave a dead zone in the middle. Grabbing in the bottom right quarter is
/// what the drag has always done, and still does; the other three quarters are
/// what this adds.
///
/// The returned pair is `(west, north)`: whether the drag moves the left edge
/// and whether it moves the top one. The shell turns that into which sibling
/// gives up the space, or which way a floating window's corner is pinned.
fn resize_edges(pos: Point<f64, Logical>, geometry: Rectangle<i32, Logical>) -> (bool, bool) {
    let centre = (
        geometry.loc.x as f64 + geometry.size.w as f64 / 2.0,
        geometry.loc.y as f64 + geometry.size.h as f64 / 2.0,
    );
    (pos.x < centre.0, pos.y < centre.1)
}

/// How `(west, north)` is spelled on the wire.
///
/// A word rather than a pair of signs: the shell reads it, and a command line
/// that says `top-left` is one somebody can also type by hand while working
/// out why a drag went the wrong way.
fn edge_name(edges: (bool, bool)) -> &'static str {
    match edges {
        (true, true) => "top-left",
        (false, true) => "top-right",
        (true, false) => "bottom-left",
        (false, false) => "bottom-right",
    }
}

/// Whether a button event is the shell's.
///
/// `grabbed` is the implicit grab a press over the shell takes: it holds until
/// the release, so a drag that starts on the shell and crosses onto a window
/// stays the shell's, exactly as it would for a client.
///
/// The other way round, it does not. A press over a window is that window's,
/// and where the pointer has wandered to by the time it comes up does not
/// change that — so `over_shell` only counts for a press. Without that, a
/// press on a window released over empty space arrived at the page as a button
/// up with no button down before it.
fn shell_gets_button(grabbed: bool, over_shell: bool, pressed: bool) -> bool {
    grabbed || (pressed && over_shell)
}

/// Whether this event is a key or button coming back up.
///
/// The one thing a blank has to tell apart: `blank` is bound to a chord, and
/// the hand that pressed it has to come off it. Everything else — a press, a
/// moved mouse, a finger — is somebody asking for the screens back, and is
/// answered on the spot rather than after a clock the C build ran
/// (`crate::idle::Idle::activity`).
fn activity_kind<I: InputBackend>(event: &InputEvent<I>) -> crate::idle::Activity {
    let up = match event {
        InputEvent::Keyboard { event, .. } => {
            event.state() == smithay::backend::input::KeyState::Released
        }
        InputEvent::PointerButton { event, .. } => event.state() == ButtonState::Released,
        _ => false,
    };
    if up {
        crate::idle::Activity::Release
    } else {
        crate::idle::Activity::Deliberate
    }
}

/// Take the press this release pairs with, if the compositor is holding it.
///
/// `false` means nobody took the press, so the release is an ordinary one.
fn take_suppressed(keys: &mut Vec<Keysym>, sym: Keysym) -> bool {
    match keys.iter().position(|held| *held == sym) {
        Some(at) => {
            keys.remove(at);
            true
        }
        None => false,
    }
}

/// The end of a key hold, whichever path the release arrived on.
///
/// A `long_press+` or `repeating+` binding is cancelled here — taking its
/// entry out is what stops the timer firing — and a global shortcut that was
/// held is queued as deactivated, because an application holding a microphone
/// open on a push-to-talk key has to hear that it came up. The physical
/// release and `release_injected_key` (a libei client that vanished mid-chord)
/// both run this; before, only the former did, so a remote client's hold
/// repeated for ever.
///
/// The timer source itself is removed by `ViewportState::finish_key_hold`,
/// which every caller goes through: emptying the table alone leaves a source
/// in the loop that a re-press has already given something to do.
fn finish_key_hold(
    code: u32,
    long_press_pending: &mut std::collections::HashMap<u32, crate::binding::Action>,
    repeating_held: &mut std::collections::HashMap<u32, crate::binding::Action>,
    shortcuts_held: &mut Vec<(u32, crate::shortcuts::Fired)>,
    shortcuts_to_announce: &mut Vec<(bool, crate::shortcuts::Fired)>,
) -> bool {
    long_press_pending.remove(&code);
    repeating_held.remove(&code);
    match shortcuts_held.iter().position(|(held, _)| *held == code) {
        Some(at) => {
            let (_, fired) = shortcuts_held.remove(at);
            shortcuts_to_announce.push((false, fired));
            true
        }
        None => false,
    }
}

/// Whether this event is someone using the pointer.
///
/// What `cursor.hide_after_ms` measures, and the reason it is not simply every
/// input event: typing is what someone does while the mouse sits still, and
/// counting a keystroke would keep the cursor up for exactly the person who
/// asked for it to go away. Touch is out for the other reason — a finger on a
/// touchscreen moves no cursor, so waking one would put an arrow on a screen
/// that had none.
///
/// A tablet tool counts: it draws the cursor like a mouse does, through
/// `tablet_cursor_status`.
fn uses_the_pointer<I: InputBackend>(event: &InputEvent<I>) -> bool {
    matches!(
        event,
        InputEvent::PointerMotion { .. }
            | InputEvent::PointerMotionAbsolute { .. }
            | InputEvent::PointerButton { .. }
            | InputEvent::PointerAxis { .. }
            | InputEvent::GestureSwipeBegin { .. }
            | InputEvent::GestureSwipeUpdate { .. }
            | InputEvent::GestureSwipeEnd { .. }
            | InputEvent::GesturePinchBegin { .. }
            | InputEvent::GesturePinchUpdate { .. }
            | InputEvent::GesturePinchEnd { .. }
            | InputEvent::GestureHoldBegin { .. }
            | InputEvent::GestureHoldEnd { .. }
            | InputEvent::TabletToolAxis { .. }
            | InputEvent::TabletToolProximity { .. }
            | InputEvent::TabletToolTip { .. }
            | InputEvent::TabletToolButton { .. }
    )
}

/// What a device's scroll events are multiplied by, and whether its touchpad
/// scroll is dressed up as wheel steps.
///
/// The two settings libinput cannot carry on the device itself: a scroll
/// factor is applied to the events as they arrive rather than programmed into
/// the device, so the merged config is consulted on the axis path. Only these
/// two fields leave the cache, and both are `Copy` — a lookup clones nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScrollSettings {
    scroll_factor: Option<f64>,
    emulate_discrete_scroll: Option<bool>,
}

/// A device's resolved [`ScrollSettings`], and what they were resolved from.
struct CachedScrollSettings {
    /// The config contents behind `settings`, as [`input_config_hash`] sees
    /// them — so a reload that changes a field this cache serves is felt on
    /// the next tick, while one that does not churns nothing.
    config_hash: u64,
    /// The device's config identifier, built once and kept for its life.
    identifier: String,
    settings: ScrollSettings,
}

/// The merged config's axis fields for one device identifier.
fn scroll_settings_for(
    configs: &std::collections::HashMap<String, crate::config::InputConfig>,
    identifier: &str,
) -> ScrollSettings {
    let merged = crate::udev::merged_input_config(configs, identifier);
    ScrollSettings {
        scroll_factor: merged.scroll_factor,
        emulate_discrete_scroll: merged.emulate_discrete_scroll,
    }
}

/// The config identifier a device is known by.
///
/// Built the same way the backend builds it — `usb_id` hands back
/// (product, vendor), while the config spells vendor first — because the
/// `input` entries this looks up are keyed by that spelling.
fn device_identifier<D: smithay::backend::input::Device>(device: &D) -> String {
    match device.usb_id() {
        Some((product, vendor)) => format!("{vendor:04x}:{product:04x}:{}", device.name()),
        None => device.name(),
    }
}

/// What [`CachedScrollSettings`] was resolved against.
///
/// Hashed without allocating and folded order-independently, because a
/// `HashMap` iterates in no fixed order and the same config must always hash
/// the same. Only the fields the cache serves are hashed: the fingerprint has
/// to notice exactly the changes that would change what is cached, and
/// widening it would drop the cache on edits of fields nobody here reads.
fn input_config_hash(
    configs: &std::collections::HashMap<String, crate::config::InputConfig>,
) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut mixed = configs.len() as u64;
    for (key, config) in configs {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        config.scroll_factor.map(f64::to_bits).hash(&mut hasher);
        config.emulate_discrete_scroll.hash(&mut hasher);
        mixed ^= hasher.finish();
    }
    mixed
}

impl ViewportState {
    /// Give the keyboard a new focus, ending a client grab that would swallow
    /// the change.
    ///
    /// Smithay's XWayland and popup keyboard grabs ignore `set_focus` while
    /// they are live. A compositor-initiated change to anything other than the
    /// focus the grab itself names has to release that grab first, or
    /// `state.focused` and the shell name one surface while keys keep going to
    /// another. A change to the grab's own focus (or the current one) leaves
    /// the grab alone.
    pub(crate) fn set_keyboard_focus(
        &mut self,
        focus: Option<crate::keyboard_focus::KeyboardFocus>,
        serial: smithay::utils::Serial,
    ) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.is_grabbed() {
            let current = keyboard.current_focus();
            let grab_focus = keyboard.grab_start_data().and_then(|data| data.focus);
            if focus != current && focus != grab_focus {
                self.release_keyboard_grab_for_focus();
            }
        }
        keyboard.set_focus(self, focus, serial);
    }

    /// End a keyboard grab that stands in the way of a focus change.
    ///
    /// A popup grab owns a menu tree: unsetting the seat grab alone would leave
    /// the menu open and inert, so the tree is dismissed first (the
    /// `PopupUngrabStrategy::All` effect) and its pointer grab dropped.
    fn release_keyboard_grab_for_focus(&mut self) {
        use smithay::reexports::wayland_server::Resource as _;

        let popup_root = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|focus| {
                let surface = focus.surface().clone();
                let popup = self.popups.find_popup(&surface)?;
                smithay::desktop::find_popup_root_surface(&popup).ok()
            });
        if let Some(root) = popup_root {
            let popups: Vec<_> = smithay::desktop::PopupManager::popups_for_surface(&root)
                .map(|(popup, _)| popup)
                .collect();
            for popup in popups {
                let _ = smithay::desktop::PopupManager::dismiss_popup(&root, &popup);
            }
            self.popups.cleanup();
            if let Some(pointer) = self.seat.get_pointer() {
                let same_client = pointer
                    .grab_start_data()
                    .and_then(|data| data.focus)
                    .is_some_and(|(surface, _)| surface.id().same_client_as(&root.id()));
                if pointer.is_grabbed() && same_client {
                    pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), InputTime::now());
                }
            }
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.unset_grab(self);
        }
    }

    /// Count an event against the session's idle deadlines.
    ///
    /// Split out of `process_input_event` because input capture consumes
    /// events before they reach it: a keystroke or motion a capture session
    /// took is still somebody using the desk, and without this the blank and
    /// lock deadlines run down under the person typing and end the capture
    /// (`suspend_input_capture`) rather than the idle state.
    ///
    /// A hotplug is not somebody using the desk; those events still reach
    /// `process_input_event` for the tablet, touch and device-config
    /// lifecycle.
    pub(crate) fn note_input_activity<I: InputBackend>(&mut self, event: &InputEvent<I>) {
        if matches!(
            event,
            InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
        ) {
            return;
        }
        let woke = self.idle.activity(activity_kind(event));
        if woke {
            // The screens were off. Bring them back through the same path the
            // deadline turned them off by.
            self.set_outputs_enabled(true);
        }
        // Any deliberate input brings the brightness back at once, rather than
        // waiting for the next idle tick to notice the clock reset — a dimmed
        // desk should brighten the moment somebody touches it.
        if woke || activity_kind(event) == crate::idle::Activity::Deliberate {
            self.set_idle_dim(1.0);
        }
        // And any client that asked to be told when the session goes idle —
        // a chat program marking you away, which is not the compositor's
        // business to decide but is its business to report.
        let seat = self.seat.clone();
        self.idle_notifier_state.notify_activity(&seat);
    }

    /// The scroll settings that apply to a device, cached per device id.
    ///
    /// A high-resolution wheel delivers hundreds of axis events a second, and
    /// resolving these used to allocate the device's name, a `format!`
    /// identifier and the merged config's strings on every one. The identifier
    /// is the device's to build once and keep; the merge is the config's to
    /// redo only when the config actually changes, which the fingerprint of
    /// the fields these settings come from says.
    fn scroll_settings<D: smithay::backend::input::Device>(
        &mut self,
        device: &D,
    ) -> ScrollSettings {
        let id = device.id();
        let input_config = &self.input_config;
        let bookkeeping = &mut self.input_bookkeeping;
        let hash = *bookkeeping
            .scroll_config_hash
            .get_or_insert_with(|| input_config_hash(input_config));
        if let Some(entry) = bookkeeping.scroll_settings.get_mut(&id) {
            if entry.config_hash == hash {
                return entry.settings;
            }
            // The config changed under this device: the identifier is the
            // device's to keep for its life, only the resolution is the
            // config's to redo.
            let settings = scroll_settings_for(input_config, &entry.identifier);
            entry.settings = settings;
            entry.config_hash = hash;
            return settings;
        }
        // First sight of the device.
        let identifier = device_identifier(device);
        let settings = scroll_settings_for(input_config, &identifier);
        bookkeeping.scroll_settings.insert(
            id,
            CachedScrollSettings {
                config_hash: hash,
                identifier,
                settings,
            },
        );
        settings
    }

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        // Anything the shell asked for and has not been given yet, before this
        // event is tested against the desktop.
        //
        // `surface_under` picks what a click lands on out of the space, in the
        // space's order, so a stack owed a restack here is a click going
        // through a dialog into the window behind it — which is the fault
        // `restack` exists to prevent, arriving by a different door. The IPC
        // source pays up before it returns, so this cannot actually be owed
        // anything; it is here because "cannot" rests on calloop's ordering and
        // a click landing in the wrong window is not a thing to leave resting
        // on that.
        self.settle();

        // The idle deadlines are shared with input capture, which consumes
        // events before this function runs; a hotplug is not activity and is
        // filtered there. See `note_input_activity`.
        self.note_input_activity(&event);

        // And the pointer's own deadline, which counts a narrower set of
        // events than either of those — see `uses_the_pointer`.
        if uses_the_pointer(&event) {
            self.cursor_activity();
        }

        match event {
            InputEvent::Keyboard { event, .. } => self.on_keyboard_event(event),

            // A mouse sends relative motion; absolute is for tablets and
            // touchscreens. Handling only the latter leaves the pointer
            // pinned at the origin for the whole session.
            InputEvent::PointerMotion { event, .. } => self.on_pointer_motion(event),

            InputEvent::PointerMotionAbsolute { event, .. } => {
                self.on_pointer_motion_absolute(event)
            }

            InputEvent::PointerButton { event, .. } => self.on_pointer_button(event),

            InputEvent::PointerAxis { event, .. } => self.on_pointer_axis(event),

            // A device appearing. A tablet has to be added to the seat before
            // a client can be told anything about it, and libinput is the only
            // thing that knows one is there.
            InputEvent::DeviceAdded { device } => self.on_device_added(device),
            InputEvent::DeviceRemoved { device } => self.on_device_removed(device),

            // A tablet pen moving. It carries what a mouse cannot: pressure,
            // tilt, and which end of the pen is down — which is the whole
            // reason a drawing program wants the protocol rather than the
            // pointer.
            InputEvent::TabletToolAxis { event, .. } => self.on_tablet_tool_axis(event),

            // The pen coming within range of the tablet, or leaving it.
            InputEvent::TabletToolProximity { event, .. } => self.on_tablet_tool_proximity(event),

            // The pen touching the tablet, which is a click that also takes
            // the keyboard: there is nothing else to focus with.
            InputEvent::TabletToolTip { event, .. } => self.on_tablet_tool_tip(event),

            InputEvent::TabletToolButton { event, .. } => self.on_tablet_tool_button(event),

            // Touchpad gestures forward whole unless this finger count has a
            // configured binding. Capture is decided at begin: waiting for a
            // threshold would leak a partial sequence to the client.
            InputEvent::GestureSwipeBegin { event, .. } => self.on_gesture_swipe_begin(event),
            InputEvent::GestureSwipeUpdate { event, .. } => self.on_gesture_swipe_update(event),
            InputEvent::GestureSwipeEnd { event, .. } => self.on_gesture_swipe_end(event),
            InputEvent::GesturePinchBegin { event, .. } => self.on_gesture_pinch_begin(event),
            InputEvent::GesturePinchUpdate { event, .. } => self.on_gesture_pinch_update(event),
            InputEvent::GesturePinchEnd { event, .. } => self.on_gesture_pinch_end(event),
            // A hold is how a touchpad says fingers are resting: what stops
            // kinetic scrolling when a hand comes down on it.
            InputEvent::GestureHoldBegin { event, .. } => self.on_gesture_hold_begin(event),
            InputEvent::GestureHoldEnd { event, .. } => self.on_gesture_hold_end(event),

            // Touch. A tap is not a click: the pointer is not moved and no
            // button is sent, because a client that supports touch expects
            // touch — and one that does not is better served by nothing than
            // by a pointer that teleports to wherever a finger landed.
            InputEvent::TouchDown { event, .. } => self.on_touch_down(event),

            InputEvent::TouchMotion { event, .. } => self.on_touch_motion(event),

            InputEvent::TouchUp { event, .. } => self.on_touch_up(event),

            // The end of one set of simultaneous touches, which is how a
            // client knows a two-finger gesture was two fingers rather than
            // two taps.
            InputEvent::TouchFrame { .. } => {
                if let Some(touch) = self.seat.get_touch() {
                    touch.frame(self);
                }
            }

            // The compositor has taken the sequence over — a gesture, or a
            // device going away mid-touch. A client that is not told this is
            // left with a finger down that never lifts.
            InputEvent::TouchCancel { .. } => {
                if let Some(touch) = self.seat.get_touch() {
                    touch.cancel(self);
                }
            }

            _ => {}
        }
        // A drag ended from inside a pointer operation only scheduled its
        // re-hit-test; run it now that the pointer has come back out.
        self.flush_pointer_refresh();
    }

    /// One key press or release.
    fn on_keyboard_event<E: KeyboardKeyEvent<I>, I: InputBackend>(&mut self, event: E) {
        let code = event.key_code();
        let state = event.state();
        let time = Event::time(&event);
        self.on_keyboard_key(code, state, time);
    }

    /// One key press or release, by keycode, state and time.
    ///
    /// Split from `on_keyboard_event` for the RemoteDesktop portal, which has
    /// no backend event to wrap: every key path — the lock floor, the chooser,
    /// shortcuts, the binding table and the shell page — runs here, so a
    /// remote key is treated exactly like a physical one.
    pub(crate) fn on_keyboard_key(
        &mut self,
        key_code: smithay::input::keyboard::Keycode,
        key_state: smithay::backend::input::KeyState,
        time: InputTime,
    ) {
        // A grab can be installed *after* the lock: an input method's
        // `grab_keyboard`, or a menu opened by a client that was
        // already running. Those request handlers have no lock check
        // to consult, so this is the floor — before Smithay forwards
        // the key to whatever grab is current, take that grab away and
        // put the lock screen back on the seat. Locked keys pay for
        // this; every other key pays nothing.
        if self.locked {
            self.release_input_grabs();
            self.refocus_lock();
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.note_user_action_serial(serial);
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let pressed = key_state == smithay::backend::input::KeyState::Pressed;
        // Worked out before the keyboard's state is borrowed by the
        // filter, which is where it is needed.
        let inhibited = self.shortcuts_inhibited();
        // Nothing holds the keyboard, so the keys are the shell's.
        //
        // By who actually holds focus rather than by whether a window
        // is focused: a layer surface — a launcher, a lock screen —
        // takes focus without being a toplevel, and checking the
        // focused window alone would deliver its keystrokes to the
        // page instead, leaving the launcher unable to type
        // (`src/input.c:1052`).
        let to_shell = keyboard.current_focus().is_none() && self.shell_is_up();
        // The modifiers are read only by a page, so they are only worth
        // computing when there is one; without the web engine they go
        // nowhere, and the placeholder only keeps the key's shape.
        #[cfg(feature = "wpe")]
        let modifiers_now = self.shell_modifiers();
        #[cfg(not(feature = "wpe"))]
        let modifiers_now = 0;

        // What the focused client currently believes is held. Compared
        // against the state after the event, below.
        let mods_before = keyboard.modifier_state();

        // The filter runs with the keyboard's state borrowed, so it
        // decides *what* to do and the action is carried out after.
        let action = keyboard.input::<Option<Action>, _>(
            self,
            key_code,
            key_state,
            serial,
            time,
            |state, modifiers, handle| {
                let keysym = handle.modified_sym();
                // The key this event is *about*, with the modifiers
                // taken off. `modified_sym` differs between a press and
                // its release when a modifier is let go first — Shift
                // then q gives `Q` on the way down and `q` on the way up
                // — so every piece of bookkeeping paired across the two
                // halves is keyed by this, and `keysym` is left to the
                // places that want the symbol as typed.
                let unmodified_sym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or(keysym);
                let unmodified = unmodified_sym.raw();
                if pressed {
                    // The chooser owns the keyboard while it is up, ahead of
                    // every other claim on the key — including a client's
                    // shortcut inhibitor.
                    //
                    // Everything is taken, not only the keys it uses: a
                    // keystroke that fell through would go to whatever
                    // was focused before the share was asked for, which
                    // is a password typed into a terminal the user is
                    // not looking at. And it has to be decided before the
                    // inhibitor below, because that path forwards any key
                    // it does not recognise as a bypassing binding: a
                    // browser asking for a share — the one client that
                    // always has an inhibitor armed on this dialog — would
                    // otherwise receive the Return and Escape meant to
                    // answer the consent prompt, and the prompt could not
                    // be confirmed or cancelled from the keyboard at all.
                    //
                    // A VT switch is taken by the chooser too, as it is
                    // for an uninhibited client: the session is not the
                    // user's to leave mid-answer, and coming back finds the
                    // same prompt.
                    if state.picker.is_some() {
                        state.suppressed_keys.push(unmodified_sym);
                        return FilterResult::Intercept(
                            picker_pick(keysym)
                                .map(Action::Pick)
                                .or(Some(Action::Swallow)),
                        );
                    }
                    // The compositor's own chords next: those have to
                    // work even when a binding table is broken.
                    // A client holding an inhibitor gets everything
                    // except a VT switch. That one is the session's
                    // rather than this seat's — a client cannot be
                    // allowed to take the only way off a frozen
                    // desktop, and no client inside a VT has any use
                    // for the chord that leaves it.
                    if inhibited {
                        match shortcut(modifiers, keysym) {
                            Some(action @ Action::SwitchVt(_)) => {
                                state.suppressed_keys.push(unmodified_sym);
                                return FilterResult::Intercept(Some(action));
                            }
                            // A binding that asks to bypass the
                            // inhibitor falls through to the binding
                            // match below; everything else is the
                            // client's. The portal shortcuts below
                            // have no such flag, so they stay gated
                            // on `!inhibited` there.
                            _ => {
                                let bypasses = crate::binding::find_binding(
                                    &state.bindings,
                                    modifiers,
                                    unmodified,
                                    &state.binding_mode,
                                    state.locked,
                                    false,
                                    state.current_input_device.as_deref(),
                                )
                                .is_some_and(|bound| bound.dont_inhibit);
                                if !bypasses {
                                    return FilterResult::Forward;
                                }
                            }
                        }
                    }

                    if let Some(action) = shortcut(modifiers, keysym) {
                        // VT switching still works while locked — it
                        // is the session's, not this seat's, and a
                        // locked session on another VT is still
                        // locked. Quitting does not: it would drop the
                        // lock along with the compositor. Forwarded
                        // rather than swallowed, so Ctrl+Alt+Backspace
                        // still reaches the lock screen as keys.
                        if state.locked && !matches!(action, Action::SwitchVt(_)) {
                            return FilterResult::Forward;
                        }
                        // Remembered so the release is swallowed too;
                        // a client that saw only the release would
                        // think the key was stuck.
                        state.suppressed_keys.push(unmodified_sym);
                        return FilterResult::Intercept(Some(action));
                    }
                    // The *unmodified* keysym, computed above: a chord
                    // is written "Mod4+Shift+q", and the key is still
                    // q. Matching the modified symbol would look for Q
                    // and never find it.

                    // A global shortcut, but only after everything
                    // above has declined the key. An application that
                    // asks for a chord this desktop is already using
                    // gets a grant that never fires, rather than a
                    // terminal that stops opening — the desk's own
                    // keymap is not something a portal call may
                    // change. See `crate::shortcuts`.
                    //
                    // Not while locked: a grant can run a command or
                    // drive push-to-talk, and the session is not the
                    // user's to hand that to. The key falls through to
                    // the lock screen below, exactly as a non-`locked`
                    // binding does — the `match_binding` gate is not
                    // enough here because this path precedes it.
                    if !state.locked && !inhibited {
                        if let Some(fired) = state.shortcut_for(modifiers, unmodified) {
                            state.suppressed_keys.push(unmodified_sym);
                            state.shortcuts_to_announce.push((true, fired.clone()));
                            // Remembered by the key it arrived on — the
                            // unmodified one, because the release is
                            // matched by it and by then the modifiers
                            // may already be up.
                            state.shortcuts_held.push((unmodified, fired));
                            return FilterResult::Intercept(Some(Action::Swallow));
                        }
                    }

                    match crate::binding::find_binding(
                        &state.bindings,
                        modifiers,
                        unmodified,
                        &state.binding_mode,
                        state.locked,
                        false,
                        state.current_input_device.as_deref(),
                    ) {
                        Some(bound) => {
                            let action = bound.action.clone();
                            let non_consuming = bound.non_consuming;
                            let auto_consuming = bound.auto_consuming;
                            let long_press = bound.long_press;
                            let repeating = bound.repeating;

                            // A `long_press+` binding is not fired
                            // yet: a timer owns it for the length of
                            // the hold, and the release takes it back
                            // if the key comes up first. The key is
                            // kept from the client for the whole hold
                            // so a tap cannot do both.
                            if long_press {
                                state.suppressed_keys.push(unmodified_sym);
                                state.arm_long_press(unmodified, action);
                                FilterResult::Intercept(Some(Action::Swallow))
                            } else if repeating {
                                state.arm_repeating(unmodified, action.clone());
                                if should_suppress_repeating_press(non_consuming) {
                                    state.suppressed_keys.push(unmodified_sym);
                                    FilterResult::Intercept(Some(Action::Bound(action)))
                                } else {
                                    state.deferred_bindings.push(action);
                                    FilterResult::Forward
                                }
                            } else if non_consuming {
                                // A `non_consuming+` binding runs and
                                // lets the key through. The action is
                                // left for after the filter, which
                                // cannot both intercept and forward.
                                state.deferred_bindings.push(action);
                                FilterResult::Forward
                            } else if auto_consuming && !state.binding_will_act(&action) {
                                // `auto_consuming+`: the dispatcher has
                                // nothing to act on, so the key is given
                                // back — and the no-op is not run either.
                                // Running it anyway is what put a key in a
                                // client *and* a dispatcher on the desk
                                // doing the same thing whenever the
                                // prediction was wrong (a `focus+` with
                                // nothing focused, which `focus_direction`
                                // still answers): see `binding_will_act`.
                                FilterResult::Forward
                            } else {
                                state.suppressed_keys.push(unmodified_sym);
                                FilterResult::Intercept(Some(Action::Bound(action)))
                            }
                        }
                        // To the page, which is the only thing left
                        // that could want it. Intercepted rather than
                        // forwarded because forwarding it goes
                        // nowhere: there is no focused surface, which
                        // is why it is the shell's in the first place.
                        //
                        // While locked, forward instead: the key
                        // belongs to the lock screen (the password),
                        // not the page.
                        None if to_shell => {
                            if state.locked {
                                return FilterResult::Forward;
                            }
                            state.suppressed_keys.push(unmodified_sym);
                            // Remember that it was the page's, so the
                            // release goes there even if a click moves
                            // focus to a window before it comes up —
                            // with the keycode the press sent, for the
                            // release no device will ever send.
                            state
                                .input_bookkeeping
                                .remember_web_key(unmodified_sym, handle.raw_code().raw());
                            FilterResult::Intercept(Some(Action::Web(web_key(
                                handle.raw_code().raw(),
                                keysym.raw(),
                                true,
                                modifiers_now,
                                time.millis(),
                            ))))
                        }
                        None => FilterResult::Forward,
                    }
                } else {
                    // The release half. A key whose press was kept is
                    // released to whoever kept it, and a `release+`
                    // binding fires. Both can happen: the same chord
                    // may have a press binding and a release one.
                    //
                    // A held `long_press+` or `repeating+` binding
                    // ends here: taking it out is what cancels the
                    // hold and stops the repeat. A push-to-talk
                    // shortcut is told it came up at the same time.
                    // The armed timer goes with it — see
                    // `ViewportState::finish_key_hold`.
                    state.finish_key_hold(unmodified);
                    let mut result = FilterResult::Forward;
                    // Whose release this is was decided by the press,
                    // not by where focus is now: a page-bound key that
                    // was held while a click focused a window still
                    // belongs to the page, or the page latches it.
                    let web = state.input_bookkeeping.release_web_key(unmodified_sym);
                    // Whether the compositor kept the press. This is also
                    // what a `release+` binding below is allowed to take:
                    // only a release whose press the client never saw can
                    // be swallowed.
                    let taken = take_suppressed(&mut state.suppressed_keys, unmodified_sym);
                    if taken {
                        result = if web {
                            FilterResult::Intercept(Some(Action::Web(web_key(
                                handle.raw_code().raw(),
                                keysym.raw(),
                                false,
                                modifiers_now,
                                time.millis(),
                            ))))
                        } else {
                            FilterResult::Intercept(Some(Action::Swallow))
                        };
                    } else if web {
                        // The suppression is already gone — the press
                        // was released through `release_injected_key`,
                        // say — but the page saw it go down and still
                        // has to see it come up.
                        result = FilterResult::Intercept(Some(Action::Web(web_key(
                            handle.raw_code().raw(),
                            keysym.raw(),
                            false,
                            modifiers_now,
                            time.millis(),
                        ))));
                    }

                    // The unmodified symbol, as on the press half.
                    let unmodified = handle
                        .raw_latin_sym_or_raw_current_sym()
                        .map(|sym| sym.raw())
                        .unwrap_or_else(|| keysym.raw());
                    if state.picker.is_none() {
                        if let Some(bound) = crate::binding::find_binding(
                            &state.bindings,
                            modifiers,
                            unmodified,
                            &state.binding_mode,
                            state.locked,
                            true,
                            state.current_input_device.as_deref(),
                        ) {
                            if allow_release_binding(
                                state.picker.is_some(),
                                inhibited,
                                bound.dont_inhibit,
                            ) {
                                let action = bound.action.clone();
                                // Whether the dispatcher has anything to act
                                // on, read once: the action runs after the
                                // filter and cannot report back.
                                let acts = !bound.auto_consuming || state.binding_will_act(&action);
                                if acts {
                                    // Consuming is only possible when the
                                    // compositor kept the press: a release the
                                    // client saw go down has to reach it, or
                                    // the key repeats for ever. Everything else
                                    // runs the action and lets `result` stand —
                                    // the release goes back to the client (or
                                    // to the page) untaken.
                                    if release_binding_takes(taken, web, bound.non_consuming) {
                                        result =
                                            FilterResult::Intercept(Some(Action::Bound(action)));
                                    } else {
                                        state.deferred_bindings.push(action);
                                    }
                                }
                            }
                        }
                    }
                    result
                }
            },
        );

        let intercepted = action.is_some();
        if let Some(action) = action.flatten() {
            self.handle_action(action);
        }
        // `non_consuming+` bindings, which could not be run from inside
        // the filter. Drained rather than indexed so an action that
        // itself defers one — nothing does today — cannot alias the
        // vector it is being read from.
        if !self.deferred_bindings.is_empty() {
            let deferred: Vec<_> = std::mem::take(&mut self.deferred_bindings);
            for action in deferred {
                self.run_binding(action);
            }
        }

        // A key press puts the cursor away when the config file asks
        // for it. Here rather than inside the filter: the filter is
        // borrowed and only decides what to do with the key, and this
        // is about the pointer image, which is nobody's decision but
        // the pointer's. The next motion brings it back through
        // `cursor_activity`.
        if pressed && self.cursor_hide.key_press() {
            self.needs_render = true;
        }

        // Tell the focused client about a modifier it did not see
        // change.
        //
        // Smithay sends the modifier update as part of forwarding a
        // key, and an intercepted key is never forwarded — so a
        // modifier the compositor took for itself changes state
        // silently as far as the client is concerned. Mod4 is one:
        // it goes to the shell so the bar can appear while it is held,
        // which means both its press and its release are intercepted.
        //
        // What that produced: `Mod4+Return` opens a terminal, the
        // terminal takes focus while the key is still physically down,
        // and its `enter` correctly reports Mod4 depressed. Releasing
        // Mod4 was then intercepted and the terminal was never told —
        // so it read every following key as Mod4+key. Arrows did
        // nothing, and letters looked fine because by the time anyone
        // typed one something unrelated had pushed a fresh modifier
        // state out. It cleared as soon as focus moved away and back,
        // which is why opening a second window "fixed" it.
        if intercepted && keyboard.modifier_state() != mods_before {
            keyboard.advertise_modifier_state(self);
        }

        // Anything the filter noticed a global shortcut on, announced
        // now that the keyboard's own borrow has ended.
        self.flush_shortcuts();

        // And any libei client, for the same reason from further away:
        // a remote session composes its own chords and cannot see the
        // desk. See `sync_eis_modifiers`. Not conditional on
        // `intercepted` — a modifier the compositor forwarded reached
        // the focused client and still never reached the socket.
        self.sync_eis_modifiers();

        // Whether the logo key is held, which is what the bar rides on
        // when it is set to appear only while Mod4 is down. After the key
        // has been processed, or the state read is the one before it; only
        // on a change, and only while the bar is on "auto". The rule lives
        // in `sync_logo_held`, shared with the injection and release-sweep
        // paths that change the same modifiers without a physical key.
        self.sync_logo_held();
    }

    /// Relative pointer motion from a mouse.
    fn on_pointer_motion<E: PointerMotionEvent<I>, I: InputBackend>(&mut self, event: E) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let from = pointer.current_location();
        // One stack resolution for the whole event: the constraint check at
        // `from`, the motion's hit test at the new point and the follow-mouse
        // window test all read it instead of walking the Space each time.
        let stack = self.hit_stack();
        let under = self.surface_under_in(from, &stack);

        // What the client under the pointer has asked for, if
        // anything. Read before the pointer moves, because a
        // constraint applies to where it is now.
        let (locked, confine_to) = self.pointer_constraint(&pointer, under.as_ref(), from);
        self.note_pointer_motion(
            from,
            event.delta(),
            locked,
            confine_to.as_ref(),
            under.is_some(),
        );

        // Relative motion first, and always. It is what a game reads,
        // and a locked pointer has nothing else to go on — an absolute
        // position saturates at the screen edge, which is a game that
        // can only turn so far.
        pointer.relative_motion(
            self,
            under.clone(),
            &smithay::input::pointer::RelativeMotionEvent {
                delta: event.delta(),
                delta_unaccel: event.delta_unaccel(),
                time: event.time(),
            },
        );

        if locked {
            // The cursor does not move at all. That is the point: it
            // neither escapes onto the other monitor mid-fight nor
            // generates absolute motion the game would misread.
            pointer.frame(self);
            return;
        }

        self.move_pointer_in(
            from,
            event.delta(),
            confine_to.as_ref(),
            event.time(),
            &stack,
        );
    }

    /// Absolute pointer motion, from a tablet or touchscreen.
    fn on_pointer_motion_absolute<
        E: smithay::backend::input::PointerMotionAbsoluteEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        let Some(pos) = self.touch_position(&event) else {
            return;
        };
        // A tablet in absolute mode names a place on the glass, and
        // under the magnifier the glass is showing a blown-up piece of
        // the layout. A relative mouse does not come through here and
        // must not be put through this — see
        // `ViewportState::glass_to_content`.
        self.pointer_absolute_to(pos, event.time());
    }

    /// A pointer button press or release.
    fn on_pointer_button<E: PointerButtonEvent<I>, I: InputBackend>(&mut self, event: E) {
        // The keyboard path's floor, for the pointer: a grab installed
        // after the lock (a popup, a drag-and-drop) would otherwise receive
        // this button — Smithay forwards to the grab, not to the surface
        // under the cursor — and the `refresh_pointer_focus` below is
        // skipped for exactly that grabbed case. Released first, every
        // locked press and release; unlocked input pays nothing.
        if self.locked {
            self.release_input_grabs();
        }
        self.on_pointer_button_at(event.button_code(), event.state(), event.time());
    }

    /// A pointer button press or release, by button, state and time.
    ///
    /// Split from `on_pointer_button` for the one caller that has a button
    /// to release but no backend event to release it with: a libei client
    /// that disconnects mid-press (see
    /// `crate::libei::ViewportState::release_held`). Its presses travelled
    /// the backend path, so their releases have to travel the bookkeeping
    /// that path runs — ending a Mod4 drag, dropping the shell's grab
    /// record and telling the shell the button came up, answering the
    /// `click+`/`drag+` decision and forgetting a binding suppression —
    /// rather than a bare `pointer.button`, which forwards a release for
    /// a press the drag or the binding swallowed and strands every one of
    /// those records behind it. No idle or cursor activity is counted
    /// here, for the same reason `release_injected_key` counts none: the
    /// hand that let go is gone, and a client that died is not activity.
    pub(crate) fn on_pointer_button_at(
        &mut self,
        button: u32,
        state: ButtonState,
        time: InputTime,
    ) {
        let (Some(pointer), Some(keyboard)) = (self.seat.get_pointer(), self.seat.get_keyboard())
        else {
            return;
        };
        // Subsurface stacking changes have no compositor callback.
        // Re-hit-test the first press so an immediate place_above,
        // place_below or role destruction cannot receive one stale
        // click before ordinary pointer motion repairs focus.
        if state == ButtonState::Pressed && !pointer.is_grabbed() {
            let _ = self.refresh_pointer_focus();
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.note_user_action_serial(serial);

        // An xdg-shell move/resize replaced the client's implicit
        // click grab with our own. That grab owns every button until
        // the initiating one is released.
        if self
            .pointer_drag
            .as_ref()
            .is_some_and(|drag| drag.client_requested)
        {
            self.input_bookkeeping
                .note_pointer_button(button, state == ButtonState::Pressed);
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
            // The grab's `unset` ended the drag while Smithay held the
            // pointer's grab lock; ask now that the pointer call has returned
            // (see `finish_pointer_drag`).
            self.flush_pointer_refresh();
            return;
        }

        // Mod4 and a button drags the window under the pointer: left
        // moves it, right resizes it. The chord every tiling
        // compositor has, and what makes a floating window usable
        // without a titlebar to grab — this compositor draws none,
        // because the shell draws the frame.
        //
        // The shell has done the arithmetic for both since it was
        // written, and nothing ever sent it: `layout.move.delta` and
        // `layout.resize.delta` had a handler, a comment saying the
        // compositor forwards the drag, and no sender anywhere.
        //
        // While one is running the buttons are its own, so that is
        // settled first.
        match drag_effect(
            self.pointer_drag.as_ref().map(|drag| drag.button),
            button,
            state == ButtonState::Pressed,
        ) {
            DragEffect::End => {
                self.finish_pointer_drag();
                self.flush_pointer_refresh();
                // The hand has let go, and the shell has been drawing
                // without its animations for as long as the deltas
                // were arriving — a window under the pointer must not
                // ease toward it. Saying so is what puts the desktop
                // back under the ordinary rules on the next frame
                // rather than a timeout later. The shell has that
                // timeout as well, for the gesture that ends without a
                // release: a VT switch takes the pointer away and no
                // button is ever reported up.
                return;
            }
            DragEffect::Swallow => {
                // The drag's own release is `End`, so any release
                // swallowed here belongs to another button — one whose
                // press may already have opened the records below.
                // The event itself still goes nowhere, but the records
                // cannot wait for a release that is not coming.
                if state == ButtonState::Released {
                    discard_button_records(
                        &mut self.pending_click,
                        &mut self.shell_grabbed_buttons,
                        &mut self.input_bookkeeping,
                        button,
                    );
                }
                return;
            }
            DragEffect::Free => {}
        }

        // A configured mouse binding, fired on the half it names like
        // a key binding is: `release+` is matched on the button coming
        // up, below, and a binding without it on the press here. The
        // modifier prefix is the keyboard's, exactly as in a chord:
        // `Mod4+Mouse4=shell workspace.switch 1` needs Mod4 held. Runs
        // before the drag line so a bound button is the user's gesture,
        // not the window's.
        if state == ButtonState::Pressed {
            if let Some(bound) = crate::binding::find_button(
                &self.bindings,
                &keyboard.modifier_state(),
                button,
                &self.binding_mode,
                self.locked,
                false,
                self.current_input_device.as_deref(),
            ) {
                let action = bound.action.clone();
                let click = bound.click;
                let drag = bound.drag;
                let non_consuming = bound.non_consuming;
                // Whether the dispatcher has anything to act on, for
                // `auto_consuming+`. Read once, with everything else this
                // needs out of `bound`: the borrow of the binding table has to
                // end before the action runs.
                let acts = !bound.auto_consuming || self.binding_will_act(&action);
                if click || drag {
                    // Held until the release decides. The button is
                    // kept from the client either way; what the two
                    // flags choose is whether the release runs the
                    // action or does nothing.
                    self.pending_click
                        .insert(button, (action, pointer.current_location(), click));
                    self.input_bookkeeping.suppress_button(button);
                    return;
                }
                if acts {
                    self.handle_action(Action::Bound(action));
                }
                if acts && !non_consuming {
                    // Not forwarded: the button was bound, and handing
                    // a press it did not ask for to a client would
                    // leave it thinking the button is still down.
                    self.input_bookkeeping.suppress_button(button);
                    return;
                }
                // `non_consuming+`: the action has run, and the button
                // goes on to the client like any other. `auto_consuming+`
                // with nothing to act on is the same from here: nothing
                // ran, and the button is the client's.
            }
        } else {
            // A `click+` or `drag+` binding: the distance between the
            // press and the release is the whole question. The press
            // kept the decision, so the release answers it.
            let pending = self.pending_click.remove(&button);
            let was_pending = pending.is_some();
            if let Some((action, from, click)) = pending {
                let at = pointer.current_location();
                let moved = ((at.x - from.x).powi(2) + (at.y - from.y).powi(2)).sqrt();
                let fires = if click {
                    moved <= self.drag_threshold
                } else {
                    moved > self.drag_threshold
                };
                if fires {
                    self.handle_action(Action::Bound(action));
                }
            }
            // The press put this button in `SUPPRESSED_BUTTONS`, and
            // this branch is the only place its release will ever be
            // seen. Forgetting it here left the entry behind, and the
            // *next* ordinary release of the same button was swallowed
            // by the branch below — a client told a button came up that
            // never went down.
            let suppressed = self.input_bookkeeping.release_suppressed(button);
            // A `release+` binding fires now, exactly as
            // `find_binding(.., true)` does for a key. It is matched
            // even when the press was consumed, because the two halves
            // are independent records and the same chord may carry
            // both.
            if let Some(bound) = crate::binding::find_button(
                &self.bindings,
                &keyboard.modifier_state(),
                button,
                &self.binding_mode,
                self.locked,
                true,
                self.current_input_device.as_deref(),
            ) {
                let action = bound.action.clone();
                // Whether the dispatcher has anything to act on. Read once:
                // the action runs after the match and cannot report back.
                let acts = !bound.auto_consuming || self.binding_will_act(&action);
                // What a consuming release may take. Only a press the client
                // never saw — one a `click+`/`drag+` decision or a consuming
                // binding kept — can have its release withheld; for the
                // ordinary case the client saw the press and has to see the
                // release too, or the button stays down for it for ever.
                let consuming = acts && !bound.non_consuming && (suppressed || was_pending);
                if acts {
                    self.handle_action(Action::Bound(action));
                }
                if consuming {
                    // The release goes no further, so the shell grab
                    // record cannot outlive it: the shell saw the
                    // press, before there was a release to match.
                    self.shell_grabbed_buttons
                        .retain(|grab| grab.button != button);
                    return;
                }
            }
            if was_pending || suppressed {
                // Nothing below may see this release: either it belongs
                // to a press a binding kept, or the press itself was
                // kept and its release goes by that record, exactly as
                // `suppressed_keys` does for a key. Without this the
                // client was handed a release for a press it never saw.
                return;
            }
        }

        // Something the shell drew in front and asked to be clicked:
        // the bar it floats over the windows, a notification, the
        // screen-share chooser.
        //
        // Nothing here is a handle for a gesture — not for dragging
        // the window underneath, which is what the old guard said, and
        // not for panning the desktop either, which is what it missed.
        // With no window under the pointer a Mod4 press on the bar
        // started a *pan*, was swallowed by it, and never reached the
        // page: in `bar: auto` the bar is on screen only while Mod4 is
        // held, so every click it could ever receive arrived with that
        // modifier down and was taken for a gesture. What that looks
        // like is a bar whose workspace pills and window titles do
        // nothing at all.
        let pos = pointer.current_location();
        let top_layer = self.layer_hit_at(pos, true);
        let on_overlay = crate::pointer::over_overlay(&self.shell_overlays.hits, pos);

        // Nothing is dragged, moved, resized or panned behind a lock
        // screen. `window_under` answers by geometry alone — unlike
        // `surface_under`, which refuses while locked — so the guard
        // has to be here, in front of every path that hit-tests.
        // A Top/Overlay layer surface sits above shell overlays and windows,
        // so it blocks window/desktop gestures just like a shell overlay does.
        if !self.locked
            && starts_gesture(
                state == ButtonState::Pressed,
                pointer.is_grabbed(),
                on_overlay || top_layer.is_some(),
                keyboard.modifier_state().logo,
                button,
            )
        {
            let hit = self.window_under(pointer.current_location());
            let dragging = hit.as_ref().and_then(|window| {
                self.views
                    .iter()
                    .find(|v| &v.window == window)
                    .map(|v| v.id)
            });
            // Nothing under the pointer is the desktop itself, and a
            // drag there moves the *view*: the gesture every canvas
            // has, and the one thing a plane with no edges cannot do
            // without. The shell decides what that means and a layout
            // with no view of its own ignores it, so this stays a
            // question about whether a window was hit rather than
            // about which layout is running — which the compositor
            // would be wrong about anyway the moment `layout.model`
            // switched one at runtime.
            //
            // Left only. The right button on the desktop is not a
            // resize of anything.
            let kind = match (dragging, button) {
                (Some(_), BTN_RIGHT) => crate::state::DragKind::Resize,
                (Some(_), _) => crate::state::DragKind::Move,
                (None, BTN_LEFT) => crate::state::DragKind::Pan,
                (None, _) => crate::state::DragKind::Move,
            };
            if dragging.is_some() || kind == crate::state::DragKind::Pan {
                // Which corner the resize took hold of, worked out once
                // at the press: a drag that asked again every frame
                // would change edges under the hand the moment the
                // pointer crossed the middle of the window it is
                // resizing.
                //
                // In the window's own coordinates, as `window_under`
                // tests: a window drawn scaled — a canvas at any zoom
                // but 1 — is at a different place on screen than the
                // `Space` holds it.
                let edges = hit
                    .as_ref()
                    .filter(|_| kind == crate::state::DragKind::Resize)
                    .and_then(|window| {
                        let geometry = self.space.element_geometry(window)?;
                        let pos = self.unscaled(window, pointer.current_location());
                        Some(resize_edges(pos, geometry))
                    })
                    .unwrap_or((false, false));
                self.pointer_drag = Some(crate::state::PointerDrag {
                    id: dragging.unwrap_or_default(),
                    button,
                    kind,
                    edges,
                    edge: None,
                    last: pointer.current_location(),
                    pending: (0.0, 0.0),
                    sent: None,
                    client_requested: false,
                });
                // Not forwarded. The client did not ask to be dragged
                // and a button it sees pressed and never released is a
                // button it thinks is still down.
                return;
            }
        }

        // And nothing takes the keyboard behind a lock screen either.
        // The locker's surface is the only thing that may hold it, and
        // a click where a window happens to be mapped raised that
        // window and handed it every keystroke that followed.
        //
        // A press on one of the keep-focus overlays takes nothing
        // either: the on-screen keyboard is pressed to type into
        // wherever the keyboard already is, so raising or focusing
        // anything for that press would steal the very focus its keys
        // are aimed at. See `OverlayRect::keep_focus`.
        if state == ButtonState::Pressed
            && !pointer.is_grabbed()
            && !self.locked
            && !crate::pointer::over_overlay(&self.shell_overlays.keep_focus, pos)
        {
            let hit = self.window_under(pos);
            let bottom_layer =
                if top_layer.is_none() && hit.is_none() && !self.overview && !on_overlay {
                    self.layer_hit_at(pos, false)
                } else {
                    None
                };
            match click_focus_target(
                top_layer.as_ref().map(|(_, interactivity)| *interactivity),
                on_overlay,
                self.overview,
                hit.is_some(),
                bottom_layer
                    .as_ref()
                    .map(|(_, interactivity)| *interactivity),
            ) {
                ClickFocus::Keep => {}
                ClickFocus::TopLayer => {
                    if let Some((surface, _)) = top_layer {
                        self.activate_view(NO_VIEW);
                        self.set_keyboard_focus(Some(surface.into()), serial);
                        if self.focused != NO_VIEW {
                            self.notify_focus(NO_VIEW);
                        }
                        self.release_any_capture();
                    }
                }
                ClickFocus::BottomLayer => {
                    if let Some((surface, _)) = bottom_layer {
                        self.activate_view(NO_VIEW);
                        self.set_keyboard_focus(Some(surface.into()), serial);
                        if self.focused != NO_VIEW {
                            self.notify_focus(NO_VIEW);
                        }
                        self.release_any_capture();
                    }
                }
                ClickFocus::Window => {
                    if let Some(window) = hit {
                        let id = self
                            .views
                            .iter()
                            .find(|v| v.window == window)
                            .map(|v| v.id)
                            .unwrap_or(NO_VIEW);

                        self.space.raise_element(&window, false);
                        // A click on a tiled window must not bury the
                        // floating one that was over it.
                        self.restack();
                        if id == NO_VIEW {
                            // An override-redirect X11 window: in the
                            // Space but no view — a menu or a tooltip, which
                            // placed itself. A press on it is not a focus
                            // change: the shell keeps the window the menu
                            // came from, and that window stays activated, or
                            // its own menu greys it out while it is open and
                            // the taskbar says nothing is focused. A menu
                            // that asks for the keyboard still gets it,
                            // because an X11 menu that is not focused is
                            // inert; a tooltip asks for nothing and gets
                            // nothing.
                            if let Some(focus) =
                                crate::keyboard_focus::KeyboardFocus::for_popup(&window)
                            {
                                self.set_keyboard_focus(Some(focus), serial);
                            }
                        } else {
                            // By window rather than by toplevel: an X11
                            // window has no toplevel, and reaching for one
                            // focused nothing at all.
                            if let Some(focus) =
                                crate::keyboard_focus::KeyboardFocus::for_window(&window)
                            {
                                self.set_keyboard_focus(Some(focus), serial);
                            }
                            self.activate_view(id);
                            if id != self.focused {
                                self.notify_focus(id);
                            }
                        }
                    }
                }
                ClickFocus::Shell => {
                    // The pointer is over the shell, or the overview is
                    // up and every click belongs to it.
                    self.activate_view(NO_VIEW);
                    // To the page that was clicked, where the shell is
                    // a client — a click on a web page is how anyone
                    // expects to start typing into it. With the engine
                    // in this process there is no surface to focus and
                    // the focus has to stay empty, which is what tells
                    // the key path to hand keys to the engine instead.
                    // A client grab would swallow the shell focus as well,
                    // so end it first: a click on the shell is a focus change
                    // to the shell whichever surface focus_shell_at picks.
                    if self.seat.get_keyboard().is_some_and(|k| k.is_grabbed()) {
                        self.release_keyboard_grab_for_focus();
                    }
                    if !self.focus_shell_at(Some(pos)) {
                        self.set_keyboard_focus(None, serial);
                    }
                    if self.focused != NO_VIEW {
                        self.notify_focus(NO_VIEW);
                    }
                }
            }
        }

        // To the shell, when that is where the pointer is. A press
        // holds it until release, so a drag that crosses onto a window
        // is still the shell's — the same implicit grab Wayland gives
        // a client.
        //
        // And a release goes by the grab alone. Where the pointer has
        // got to says nothing about who the button belongs to: press
        // on a window, drag off it onto the shell, let go, and the
        // page was handed a button up for a button it never saw go
        // down.
        //
        // The grab is per button, and so is this test: another button
        // held over the shell says nothing about this one. Asking
        // whether *any* button was grabbed sent every release that
        // arrived while one was held to the shell — a client's release
        // for a press the shell never saw, and its button stuck down.
        let pressed = state == ButtonState::Pressed;
        let at = pointer.current_location();
        let held = shell_grab(&self.shell_grabbed_buttons, button);
        let on_shell = shell_gets_button(held.is_some(), self.surface_under(at).is_none(), pressed);
        if on_shell && self.shell_is_up() {
            if pressed && held.is_none() {
                self.shell_grabbed_buttons
                    .push(ShellGrab { button, press: at });
            }
            // The page that saw the press, not the one under the pointer
            // now: a release belongs to the page that has the button down,
            // and on a multi-monitor desk the pointer may have crossed onto
            // another page — or off every page — by the time it comes up.
            let page = self.shell_page_at(held.map_or(at, |grab| grab.press));
            self.shell_pointer_button(page, at, button, pressed, time.millis());
        }
        if !pressed {
            // Only the button that came up: another may still be down
            // over the page, and the grab belongs to it until then.
            self.shell_grabbed_buttons
                .retain(|grab| grab.button != button);
        }

        self.input_bookkeeping.note_pointer_button(button, pressed);
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time,
            },
        );
        pointer.frame(self);
    }

    /// A scroll axis event, from a wheel or touchpad.
    fn on_pointer_axis<E: PointerAxisEvent<I>, I: InputBackend>(&mut self, event: E) {
        let source = event.source();
        // The two settings libinput cannot carry on the device itself.
        // A scroll factor is applied to the events as they arrive, so
        // the merged config is consulted here — cached per device,
        // because a high-resolution wheel must not rebuild the config
        // identifier and re-merge the config per tick. See
        // `scroll_settings`.
        let device = event.device();
        let settings = self.scroll_settings(&device);
        let factor = sanitize_scroll_factor(settings.scroll_factor);
        let emulate = settings.emulate_discrete_scroll.unwrap_or(false);
        let horizontal = scale_axis_amount(
            event.amount(Axis::Horizontal).unwrap_or_else(|| {
                event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.0
            }),
            factor,
        );
        let vertical = scale_axis_amount(
            event
                .amount(Axis::Vertical)
                .unwrap_or_else(|| event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.0),
            factor,
        );

        // A scroll binding — `Mod4+WheelUp=shell workspace.next`. Only a
        // physical wheel, not a touchpad: two-finger scroll is the
        // page's to answer, and a binding would fire on every tick of a
        // swipe. Fires once per wheel notch (axis batch) while the
        // modifier is held, and consumes the scroll — nothing is passed
        // on to the window under the pointer.
        if source != AxisSource::Finger {
            if let Some(wheel) = wheel_direction(vertical) {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    if let Some(bound) = crate::binding::find_wheel(
                        &self.bindings,
                        &keyboard.modifier_state(),
                        wheel,
                        &self.binding_mode,
                        self.locked,
                        false,
                        self.current_input_device.as_deref(),
                    ) {
                        let action = bound.action.clone();
                        let non_consuming = bound.non_consuming;
                        let acts = !bound.auto_consuming || self.binding_will_act(&action);
                        // `auto_consuming+`: a scroll that the dispatcher has
                        // nothing to act on for goes to the client, and the
                        // no-op is not run — an action on the desk *and* a
                        // scroll in the client is the double-handling the
                        // flag exists to avoid.
                        if acts {
                            self.handle_action(Action::Bound(action));
                            if !non_consuming {
                                return;
                            }
                        }
                        // `non_consuming+`: the action has run, and the
                        // scroll goes on to the client below.
                    }
                }
            }
        }

        // A wheel's discrete steps are scaled with the same factor.
        // `emulate_discrete_scroll` synthesizes them from a touchpad's
        // continuous amount, one notch per fifteen pixels — the same
        // ratio the continuous fallback above uses.
        let discrete = |axis: Axis, amount: f64| -> Option<i32> {
            scale_discrete_steps(
                event.amount_v120(axis),
                amount,
                factor,
                emulate && source == AxisSource::Finger,
            )
        };

        let mut frame = AxisFrame::new(event.time()).source(source);
        if horizontal != 0.0 {
            frame = frame.value(Axis::Horizontal, horizontal);
            if let Some(steps) = discrete(Axis::Horizontal, horizontal) {
                frame = frame.v120(Axis::Horizontal, steps);
            }
        }
        if vertical != 0.0 {
            frame = frame.value(Axis::Vertical, vertical);
            if let Some(steps) = discrete(Axis::Vertical, vertical) {
                frame = frame.v120(Axis::Vertical, steps);
            }
        }
        if source == AxisSource::Finger {
            if event.amount(Axis::Horizontal) == Some(0.0) {
                frame = frame.stop(Axis::Horizontal);
            }
            if event.amount(Axis::Vertical) == Some(0.0) {
                frame = frame.stop(Axis::Vertical);
            }
        }

        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        // Scrolling the shell: the taskbar, the notification list,
        // and a chooser longer than the screen. Compiled out without
        // `wpe` — no page, and `shell_pointer_axis` has no body there
        // — so the hit test is never asked in builds that cannot use
        // its answer.
        //
        // The hit test is asked directly rather than through
        // `refresh_pointer_focus`, which is what this used to call.
        // That refresh sends a pointer *motion* first, and a motion is
        // an absolute event with no relative component: Xwayland posts
        // such a motion on the absolute pointer device rather than the
        // relative one it drives everything else through, and a
        // Chromium-family client — Steam's client among them — reads
        // scroll valuators per device and drops the notch that arrives
        // after the switch. Nothing is lost by not refreshing: the
        // motion path runs this same hit test for every pointer event,
        // so the focus the refresh was keeping current is already
        // current, and a scroll is not a motion to be sent as one.
        #[cfg(feature = "wpe")]
        {
            let at = pointer.current_location();
            let shell_may_receive =
                !self.locked || (self.lock_owned_by_shell && self.lock_screen_is_drawing());
            if shell_may_receive && self.shell_is_up() && self.surface_under(at).is_none() {
                self.shell_pointer_axis(
                    at,
                    horizontal,
                    vertical,
                    source == AxisSource::Finger,
                    event.time().millis(),
                );
            }
        }
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// An input device appearing.
    fn on_device_added<D: smithay::backend::input::Device>(&mut self, device: D) {
        if device.has_capability(smithay::backend::input::DeviceCapability::TabletTool) {
            let descriptor = TabletDescriptor::from(&device);
            let dh = self.display_handle.clone();
            self.seat.tablet_seat().add_wp_tablet(&dh, &descriptor);
            tracing::info!("tablet: {}", descriptor.name);
        }
        // Sticky rather than toggled back off in DeviceRemoved — see
        // `osk_touch_seen`'s own doc comment in state.rs for why a
        // touchscreen unplugging mid-session should not be the thing
        // that stops the on-screen keyboard raising itself.
        if device.has_capability(smithay::backend::input::DeviceCapability::Touch)
            && !self.osk_touch_seen
        {
            self.osk_touch_seen = true;
            // Recomputed immediately rather than waiting for the next
            // commit or focus change: a touchscreen appearing after
            // login (a USB panel plugged in, a Bluetooth one paired)
            // should be able to raise the keyboard for whatever
            // already has an enabled text-input, not only for the
            // next thing focused after it.
            self.sync_osk_wanted();
        }
        // The axis settings are cached per device id — warm them here,
        // so the first scroll after a hotplug is not the one paying
        // for the identifier and the merge. See `scroll_settings`.
        self.scroll_settings(&device);
    }

    /// An input device going away.
    fn on_device_removed<D: smithay::backend::input::Device>(&mut self, device: D) {
        self.cancel_gesture();
        // The cached axis settings were this device's, and the id the
        // next device is handed may be one this one had: dropped now,
        // so a future device resolves by its own name rather than
        // inheriting this one's scroll factor.
        self.input_bookkeeping.remove_scroll_device(&device.id());
        // A keyboard that dies mid-chord sends no releases, and no
        // other path ends a hold: the repeat timer would run its
        // binding for ever and a held push-to-talk shortcut would
        // never be announced deactivated. See `release_held_keys`.
        if device.has_capability(smithay::backend::input::DeviceCapability::Keyboard) {
            self.release_held_keys();
        }
        // The pointer's half of the same problem: a press opens
        // records — the `click+`/`drag+` decision, the shell's
        // implicit grab, the binding suppression — that only a
        // release closes, and this device is not sending one. They are
        // dropped rather than paired off: unlike a key handed to the
        // page, a grabbed button is not proof the page saw the press
        // (the grab is taken even where no page covers the point), so
        // synthesizing a release could hand it an up it has no down
        // for.
        if device.has_capability(smithay::backend::input::DeviceCapability::Pointer) {
            // A press still down on the pointer that just went away will never
            // report its release. Swept through the ordinary release path so
            // the client, the shell and the drag records all hear it.
            self.release_held_buttons();
            if let Some(drag) = self.pointer_drag.as_ref() {
                if drag.client_requested {
                    if let Some(pointer) = self.seat.get_pointer() {
                        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                        pointer.unset_grab(self, serial, InputTime::now());
                    }
                } else {
                    self.finish_pointer_drag();
                }
            }
            self.pending_click.clear();
            self.shell_grabbed_buttons.clear();
            self.input_bookkeeping.clear_suppressed_buttons();
        }
        if device.has_capability(smithay::backend::input::DeviceCapability::TabletTool) {
            let seat = self.seat.tablet_seat();
            seat.remove_tablet(&TabletDescriptor::from(&device));
            // The tools belong to the tablets. With none left there is
            // nothing for a tool to be on, and a client holding one
            // would be told about pressure from a device that is in a
            // drawer.
            if seat.count_tablets() == 0 {
                seat.clear_tools();
            }
        }
    }

    /// Put the pointer at a place in the layout, as an absolute device does.
    ///
    /// Split out of the `PointerMotionAbsolute` arm above rather than left
    /// inside it because two kinds of device produce an absolute position and
    /// they disagree about only one thing: what the numbers mean before they
    /// are a place on the desk. A touchscreen or a tablet reports a fraction of
    /// the screen it is attached to, so `touch_position` and the arm above have
    /// to scale it against an output first. A libei client — see
    /// `crate::libei` — is told the layout's own coordinates in
    /// `ei_device.region` and answers in them, so there is nothing to scale and
    /// scaling anyway would put a remote pointer on the wrong monitor. What
    /// happens after the position is known is identical for both, and it is
    /// everything that matters: a pointer lock is honoured, a confinement is
    /// applied, a window being dragged follows, and the shell is told when the
    /// pointer is over it rather than over a client.
    ///
    /// Keep the device timestamp intact until each protocol converts it to the
    /// precision it carries.
    pub fn pointer_absolute_to(&mut self, pos: Point<f64, Logical>, time: InputTime) {
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };

        // A capture holds whatever device is driving the cursor, not
        // just a mouse. A pen or a touchscreen walking through an
        // active lock would move a cursor the client has been told is
        // standing still, and hand a game absolute positions it reads
        // as an enormous jump.
        let from = pointer.current_location();
        // Once, and reused: a hit test walks every window in the
        // `Space` and clones each one it walks past, and asking the
        // same question of the same point twice costs that twice.
        let under = self.surface_under(from);
        let (locked, confine_to) = self.pointer_constraint(&pointer, under.as_ref(), from);
        // Whether the pointer started over a surface, kept out of the hit
        // test: the relative event below consumes it, and the tail only
        // wants the answer.
        let over_surface = under.is_some();

        // The delta this absolute position implies. It is what a
        // captured client is driven by, and the only thing it gets:
        // the position itself is exactly what a lock withholds.
        let delta = pos - from;
        self.note_pointer_motion(from, delta, locked, confine_to.as_ref(), over_surface);
        pointer.relative_motion(
            self,
            under,
            &smithay::input::pointer::RelativeMotionEvent {
                delta,
                // Nothing accelerated it, so the raw delta is the
                // unaccelerated one.
                delta_unaccel: delta,
                time,
            },
        );
        if locked {
            pointer.frame(self);
            return;
        }
        self.move_pointer(from, delta, confine_to.as_ref(), time);
    }

    /// Whether a dispatcher has something to act on, for `auto_consuming+`.
    ///
    /// Read at match time rather than reported by the action, which runs after
    /// the keyboard filter returns and cannot give the key back. The
    /// window-targeting dispatchers are the ones that fail for want of a
    /// target — `close` and `focus` need a focused window to act on — so a
    /// chord bound to them with `auto_consuming+` reaches the client when the
    /// desk is empty. Everything else either always acts or is handed to the
    /// shell, which counts as succeeding once dispatched.
    pub(crate) fn binding_will_act(&self, action: &crate::binding::Action) -> bool {
        use crate::binding::Action;
        match action {
            Action::Close => self.views.get(self.focused).is_some(),
            // By the dispatcher's own rule, not by whether a window is
            // focused: `focus_direction` takes the nearest window when
            // nothing is focused (`crate::focus::nearest`), and hands a
            // direction with no neighbour on to the shell when crossing
            // outputs is allowed. Both of those act. Answering "no focused
            // window, so no" here mispredicted them, and the key was then
            // given back to the client *and* the focus moved anyway.
            Action::Focus(target) => !matches!(self.focus_move(target), FocusMove::Nothing),
            _ => true,
        }
    }

    /// Carry out one of the compositor's own chords.
    pub fn handle_action(&mut self, action: Action) {
        // Logged at info because a chord that was seen and a chord that never
        // arrived look identical from the outside, and the difference is the
        // whole diagnosis when a compositor will not let go of a TTY.
        if action != Action::Swallow {
            tracing::info!("chord: {action:?}");
        }

        match action {
            Action::Web(key) => self.shell_keyboard_key(key),

            Action::Pick(pick) => match pick {
                Pick::Step(delta) => self.step_screencast_pick(delta as isize),
                Pick::Confirm => self.confirm_screencast_pick(),
                Pick::Cancel => self.cancel_screencast_pick(),
            },

            Action::SwitchVt(vt) => {
                // A kiosk turns this off so the session cannot be left
                // (`src/input.c:1002`). Swallowed rather than forwarded: the
                // chord was intercepted either way, and handing
                // XF86Switch_VT_n to a client would be strange.
                if !self.vt_switching {
                    tracing::debug!("vt switching is disabled by the config");
                    return;
                }
                let Some(udev) = self.udev.as_mut() else {
                    // Nested, where the VT belongs to whatever is hosting us.
                    tracing::debug!("ignoring a VT switch: not on a real session");
                    return;
                };
                use smithay::backend::session::Session as _;
                if let Err(e) = udev.session.change_vt(vt) {
                    tracing::error!("could not switch to VT {vt}: {e}");
                }
            }
            Action::Quit => {
                tracing::info!("quit chord pressed");
                self.shutdown();
            }
            Action::ToggleCapture => match self.capture.as_mut() {
                Some(capture) => {
                    capture.toggle();
                }
                // Not nested, or a host that never agreed to hold anything
                // back. Said once rather than silently doing nothing, because
                // the chord working everywhere except where it matters is the
                // confusing version.
                None => tracing::info!(
                    "nothing to release: this session has no host holding its shortcuts back"
                ),
            },
            Action::Bound(bound) => self.run_binding(bound),
            Action::Swallow => {}
        }
    }

    /// Carry out a binding.
    fn run_binding(&mut self, action: crate::binding::Action) {
        use crate::binding::Action as Bound;

        match action {
            // With the session's environment, so `env` in the config file
            // reaches a program started by a binding — the path most of them
            // are started from.
            Bound::Exec(command) => spawn_with_env(&command, &self.child_display_env()),
            Bound::Exit => self.shutdown(),
            Bound::Close => {
                if let Some(view) = self.views.get(self.focused) {
                    view.request_close();
                }
            }
            Bound::Background => self.toggle_background_focus(),
            // The same reload `--watch-shell` fires when a file changes, and
            // the only one available when it was not asked for. See
            // [`crate::shell_watch`].
            Bound::Reload => self.reload_shells(),
            Bound::Mode(mode) => {
                tracing::info!(
                    "binding mode: {}",
                    if mode.is_empty() { "default" } else { &mode }
                );
                self.binding_mode = mode;
            }
            Bound::Focus(target) => self.focus_direction(&target),
            Bound::Appearance => {
                self.dark_mode = !self.appearance.is_dark();
                self.appearance.set_dark(self.dark_mode);
                // The shell draws this as a switch on the settings panel, so
                // the chord and the switch have to agree: a panel left open
                // while somebody presses Mod4+Shift+D would otherwise go on
                // showing the scheme the desk was in when it opened.
                self.config.dark_mode = self.dark_mode;
                self.settings_touched
                    .insert(crate::settings::SettingKey::DarkMode);
                self.notify_config();
            }
            Bound::Lock => {
                tracing::info!("lock binding");
                self.lock_session();
            }
            Bound::Blank => {
                tracing::info!("blank binding");
                self.blank_screens();
            }
            Bound::LockBlank => {
                tracing::info!("lock+blank binding");
                // The idle deadline's arrangement, asked for by hand: the
                // outputs go off now — `force_blank` flags the chord's own
                // release as the one input that does not wake them — and the
                // lock keeps them off when it lands, so the desk stays dark
                // until input wakes it to the lock screen, never to the
                // desktop. Through `lock_session` like every other lock, so
                // `idle.lock_delay` stands black first here too, and a
                // deliberate act during the delay cancels it as it would any
                // other lock.
                self.lock_next_stays_blanked = true;
                self.blank_screens();
                self.lock_session();
            }
            Bound::GameMode => {
                let want = !self.config.game_mode;
                tracing::info!("game mode {}", if want { "on" } else { "off" });
                self.config.game_mode = want;
                self.settings_touched
                    .insert(crate::settings::SettingKey::GameMode);
                self.notify_config();
            }
            Bound::Magnify(step) => {
                if self.magnifier.apply(step) {
                    tracing::info!("magnifier at {:.2}x", self.magnifier.zoom());
                    // Nothing else is damage: no surface committed, no window
                    // moved, and the pointer is exactly where it was. What
                    // changed is the transform every element is drawn through,
                    // which only this knows about.
                    self.needs_render = true;
                }
            }
            Bound::Volume {
                source,
                delta,
                mute,
            } => {
                let node = if source {
                    crate::status::SOURCE
                } else {
                    crate::status::SINK
                };
                if self.status.set_audio(node, delta, mute) {
                    self.status_tick_with_osd(Some(if source {
                        viewport_ipc::event::StatusOsd::Microphone
                    } else {
                        viewport_ipc::event::StatusOsd::Volume
                    }));
                }
            }
            Bound::Brightness(delta) => {
                if self.status.set_brightness(delta) {
                    self.status_tick_with_osd(Some(viewport_ipc::event::StatusOsd::Brightness));
                }
            }
            Bound::Shell(command) => {
                // Split on whitespace so the shell gets a verb and arguments
                // rather than a string it has to parse again.
                let mut parts = command.split_whitespace();
                let event = viewport_ipc::Event::ShellCommand {
                    command: parts.next().unwrap_or_default().to_owned(),
                    args: parts.map(str::to_owned).collect(),
                };
                self.notify(&event);
            }
        }
    }

    /// Arm the timer that fires a `long_press+` binding.
    ///
    /// The key is already suppressed when this runs, so if the timer cannot be
    /// created the action is deferred rather than the hold being swallowed for
    /// an action that will never fire.
    ///
    /// The source's token is kept in `long_press_timers`, because the table
    /// alone does not end a hold: a timer left in the loop reads the table when
    /// it fires, and a re-press of the same key has already put the *new*
    /// hold's action there for it to run. A virtual keyboard's repeated
    /// presses made that trivial — every repeat armed another source beside
    /// the first, and the oldest one fired the newest hold early.
    fn arm_long_press(&mut self, code: u32, action: crate::binding::Action) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

        self.cancel_key_timers(code);
        self.long_press_pending.insert(code, action);
        let timer = Timer::from_duration(LONG_PRESS);
        let result = self
            .loop_handle
            .insert_source(timer, move |_, _, state: &mut Self| {
                // Dropped by calloop after this returns, so the record goes
                // with it — `remove` from inside the callback is refused.
                state.long_press_timers.remove(&code);
                if let Some(action) = state.long_press_pending.remove(&code) {
                    state.run_binding(action);
                }
                TimeoutAction::Drop
            });
        match result {
            Ok(token) => {
                self.long_press_timers.insert(code, token);
            }
            Err(e) => {
                tracing::warn!("could not arm the long-press timer: {e}");
                if let Some(action) = self.long_press_pending.remove(&code) {
                    self.deferred_bindings.push(action);
                }
            }
        }
    }

    /// Arm the timer that repeats a `repeating+` binding until the key is up.
    ///
    /// The first repeat waits the keyboard's repeat delay and then fires at
    /// its repeat rate, so a held volume key steps at the speed the rest of
    /// the keyboard repeats rather than at whatever rate this loop happens to
    /// run.
    ///
    /// The token is kept for the same reason as in `arm_long_press`: the
    /// release takes the source out, so no tick of a finished hold can find
    /// the next hold's entry and step it a second time beside its own timer.
    fn arm_repeating(&mut self, code: u32, action: crate::binding::Action) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

        self.cancel_key_timers(code);
        self.repeating_held.insert(code, action);
        let delay = std::time::Duration::from_millis(
            self.keyboard_config.repeat_delay.unwrap_or(200).max(1) as u64,
        );
        let interval = std::time::Duration::from_millis(
            (1000 / self.keyboard_config.repeat_rate.unwrap_or(25).max(1)).max(1) as u64,
        );
        let timer = Timer::from_duration(delay);
        let result = self
            .loop_handle
            .insert_source(timer, move |_, _, state: &mut Self| {
                let Some(action) = state.repeating_held.get(&code).cloned() else {
                    // The release took the entry away; this source is on its
                    // way out and must not be named by the table any more.
                    state.repeat_timers.remove(&code);
                    return TimeoutAction::Drop;
                };
                state.run_binding(action);
                TimeoutAction::ToDuration(interval)
            });
        match result {
            Ok(token) => {
                self.repeat_timers.insert(code, token);
            }
            Err(e) => {
                tracing::warn!("could not arm the repeat timer: {e}");
                self.repeating_held.remove(&code);
            }
        }
    }

    /// The end of a key hold, with its timer taken off the loop.
    ///
    /// `finish_key_hold` above empties the tables; this also removes the
    /// source that was armed for them. Both are needed: the tables say whether
    /// an action is still wanted when a timer fires, but a source nobody kept
    /// a token for cannot be stopped, and a re-press of the same key puts a new
    /// action in the table for the old timer to run. Every release path ends a
    /// hold through this — the physical release, `release_injected_key` and the
    /// sweep for a device that went away with keys down.
    fn finish_key_hold(&mut self, code: u32) -> bool {
        let ended = finish_key_hold(
            code,
            &mut self.long_press_pending,
            &mut self.repeating_held,
            &mut self.shortcuts_held,
            &mut self.shortcuts_to_announce,
        );
        self.cancel_key_timers(code);
        ended
    }

    /// Take any armed `long_press+`/`repeating+` timer for a key off the loop.
    ///
    /// Called by `finish_key_hold` and before arming a hold, which is what
    /// makes a repeated press of an already-held key a re-arm rather than a
    /// second source beside the first. A source's own callback never reaches
    /// here: calloop refuses a removal from inside the callback, so the
    /// callbacks drop their own record and return `TimeoutAction::Drop`
    /// instead.
    fn cancel_key_timers(&mut self, code: u32) {
        if let Some(token) = self.long_press_timers.remove(&code) {
            self.loop_handle.remove(token);
        }
        if let Some(token) = self.repeat_timers.remove(&code) {
            self.loop_handle.remove(token);
        }
    }

    /// Tell the shell where the pointer is, if it is the shell's to know.
    ///
    /// The transitions are the point. A pointer that moves onto a window has
    /// *left* the shell, and a page that is not told keeps a `:hover` lit under
    /// whatever the pointer went to — which the C build handled by sending a
    /// negative position, and so does this (`src/web.c:492`).
    fn shell_pointer_motion(&mut self, at: Point<f64, Logical>, on_shell: bool, time: u32) {
        if !self.shell_is_up()
            || (self.locked && !(self.lock_owned_by_shell && self.lock_screen_is_drawing()))
        {
            return;
        }
        // While the shell holds the pointer it gets every position, wherever
        // the cursor has got to: that is what makes a drag survive crossing
        // onto a window.
        let on_shell = on_shell || !self.shell_grabbed_buttons.is_empty();
        if !on_shell && !self.pointer_on_shell {
            return;
        }
        self.pointer_on_shell = on_shell;
        // The modifiers are read only by a page, so they are only worth
        // computing when there is one.
        #[cfg(feature = "wpe")]
        {
            let modifiers = self.shell_modifiers();
            // Every page, and each in its own coordinates: a page that has the
            // pointer is told where, and one that does not is told it left. A
            // second page still showing a hover from the last time the pointer was
            // over it is what leaving out the second half looks like.
            for page in &self.shells {
                let local = if on_shell && page.contains(at) {
                    page.local(at)
                } else {
                    (-1.0, -1.0).into()
                };
                page.engine
                    .pointer_motion(time, local.x, local.y, modifiers);
            }
        }
        let _ = (at, time);
    }

    /// The shell page whose region holds a point, if any.
    ///
    /// A page is named by its index in `shells`. The index is only read back
    /// out for the duration of one press — the release asks this again about
    /// the *press* position — so a page restarting in between cannot matter:
    /// the same point still names whichever page is drawing there now, which
    /// is the one the shell's restart replaced.
    fn shell_page_at(&self, at: Point<f64, Logical>) -> Option<usize> {
        #[cfg(feature = "wpe")]
        {
            self.shells.iter().position(|page| page.contains(at))
        }
        #[cfg(not(feature = "wpe"))]
        {
            let _ = at;
            None
        }
    }

    fn shell_pointer_button(
        &mut self,
        page: Option<usize>,
        at: Point<f64, Logical>,
        button: u32,
        pressed: bool,
        time: u32,
    ) {
        if self.locked && !(self.lock_owned_by_shell && self.lock_screen_is_drawing()) {
            return;
        }
        // The modifiers are read only by a page, so they are only worth
        // computing when there is one.
        #[cfg(feature = "wpe")]
        {
            let modifiers = self.shell_modifiers();
            // Only the page the press went to — for a release, the page that
            // saw it go down even if the pointer has left it since. The point
            // is the release's own, so a page sees the button come up where
            // the hand is, exactly as a client with the implicit grab would.
            if let Some(page) = page.and_then(|index| self.shells.get(index)) {
                let local = page.local(at);
                page.engine
                    .pointer_button(time, local.x, local.y, button, pressed, modifiers);
            }
        }
        let _ = (page, at, button, pressed, time);
    }

    /// A scroll sent to the page under the pointer.
    ///
    /// Only the in-process backend has a page to forward it to: the callers
    /// are compiled out without `wpe`, which leaves this unreferenced there.
    #[cfg_attr(not(feature = "wpe"), allow(dead_code))]
    fn shell_pointer_axis(
        &mut self,
        at: Point<f64, Logical>,
        dx: f64,
        dy: f64,
        precise: bool,
        time: u32,
    ) {
        // The modifiers are read only by a page, so they are only worth
        // computing when there is one.
        #[cfg(feature = "wpe")]
        {
            let modifiers = self.shell_modifiers();
            if let Some(page) = self.shells.iter().find(|page| page.contains(at)) {
                let local = page.local(at);
                page.engine
                    .pointer_axis(time, local.x, local.y, dx, dy, precise, modifiers);
            }
        }
        let _ = (at, dx, dy, precise, time);
    }

    fn shell_keyboard_key(&mut self, key: WebKey) {
        // The desktop page. There is one keyboard focus and the desktop is
        // what holds it when no window does; handing the same key to a `--url`
        // page on another monitor would type into a site nobody is looking at.
        #[cfg(feature = "wpe")]
        if let Some(shell) = self
            .shells
            .iter()
            .find(|page| page.desktop)
            .map(|page| &page.engine)
        {
            shell.keyboard_key(
                key.time,
                key.keycode,
                key.keysym,
                key.pressed,
                key.modifiers,
            );
        }
        let _ = key;
    }

    /// The modifiers as WPE numbers them.
    ///
    /// Only a page reads them, so without the web engine nobody calls this.
    #[cfg_attr(not(feature = "wpe"), allow(dead_code))]
    fn shell_modifiers(&self) -> u32 {
        // WPEModifiers, from WPEEvent.h. Named rather than computed, because
        // the bit order is not the one Wayland uses and a mistake here is a
        // page that thinks Control is held.
        const CONTROL: u32 = 1 << 0;
        const SHIFT: u32 = 1 << 1;
        const ALT: u32 = 1 << 2;
        const META: u32 = 1 << 3;
        const CAPS_LOCK: u32 = 1 << 4;

        let Some(keyboard) = self.seat.get_keyboard() else {
            return 0;
        };
        let held = keyboard.modifier_state();
        let mut out = 0;
        if held.ctrl {
            out |= CONTROL;
        }
        if held.shift {
            out |= SHIFT;
        }
        if held.alt {
            out |= ALT;
        }
        if held.logo {
            out |= META;
        }
        if held.caps_lock {
            out |= CAPS_LOCK;
        }
        out
    }

    /// Carry a drag as far as the pointer has got.
    ///
    /// Deltas rather than positions: what the shell is being asked is "this
    /// much further", which is the same question whether the window is
    /// floating, tiled or in a column, and the shell answers each of those
    /// differently. Sending a position instead would make it the compositor's
    /// business where a window may be, which is the one thing this design puts
    /// on the other side.
    fn drag_to(&mut self, pos: Point<f64, Logical>) {
        /// Fast enough to track the pointer, slow enough that a mouse
        /// reporting a thousand times a second does not ask the shell for a
        /// thousand messages.
        ///
        /// A quarter of a frame rather than half of one. This throttle used to
        /// be what stopped the shell laying the desktop out faster than it is
        /// drawn — the shell now does that itself, coalescing every delta that
        /// arrives between two frames into one relayout (`gestureRelayout` in
        /// geometry.js), so what is left here is only the cost of the message.
        ///
        /// What the interval costs is accuracy, not work: whatever has arrived
        /// since the last send is still sitting in `pending` when the frame is
        /// drawn, so the window is behind the pointer by up to one interval's
        /// worth of travel, and by a *different* amount each frame as the two
        /// clocks slide past each other. That is a drag that moves unevenly
        /// while keeping up on average, which is what this is being narrowed
        /// for.
        const EVERY: std::time::Duration = std::time::Duration::from_millis(4);

        let Some(drag) = self.pointer_drag.as_mut() else {
            return;
        };
        let delta = pos - drag.last;
        drag.last = pos;
        drag.pending.0 += delta.x;
        drag.pending.1 += delta.y;

        if drag.sent.is_some_and(|at| at.elapsed() < EVERY) {
            return;
        }
        let (dx, dy) = (drag.pending.0.trunc(), drag.pending.1.trunc());
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        // What is left over stays: a drag slow enough to move less than a
        // pixel between reports still moves.
        drag.pending.0 -= dx;
        drag.pending.1 -= dy;
        drag.sent = Some(std::time::Instant::now());

        let command = match drag.kind {
            crate::state::DragKind::Resize => "layout.resize.delta",
            crate::state::DragKind::Move => "layout.move.delta",
            crate::state::DragKind::Pan => "canvas.pan.delta",
        };
        // A pan is about the desktop and names no window, so it carries the
        // delta alone. Sending an id of nothing would be a window the shell
        // would then go looking for.
        let args = match drag.kind {
            crate::state::DragKind::Pan => {
                vec![(dx as i32).to_string(), (dy as i32).to_string()]
            }
            // A resize also carries the corner it is pulling, because a delta
            // alone cannot say it: dragging left is a window growing when the
            // hand is on its left edge and shrinking when it is on the right.
            // Named rather than signed, so the shell can also say which
            // neighbour gives up the space.
            crate::state::DragKind::Resize => vec![
                drag.id.to_string(),
                (dx as i32).to_string(),
                (dy as i32).to_string(),
                drag.edge
                    .unwrap_or_else(|| edge_name(drag.edges))
                    .to_owned(),
            ],
            crate::state::DragKind::Move => vec![
                drag.id.to_string(),
                (dx as i32).to_string(),
                (dy as i32).to_string(),
            ],
        };
        let event = viewport_ipc::Event::ShellCommand {
            command: command.to_owned(),
            args,
        };
        self.notify(&event);
    }

    /// End whichever shell-owned pointer gesture is active.
    ///
    /// The re-hit-test is only scheduled here, not run: for a client-requested
    /// drag this is reached from `ClientDragGrab::unset`, which Smithay calls
    /// while holding the pointer's grab mutex (from `PointerHandle::button`'s
    /// `run_grab_with_inner_handle`). `refresh_pointer_focus` calls
    /// `PointerHandle::motion`, which locks that same non-reentrant mutex — the
    /// compositor deadlocked on the release of any `xdg_toplevel.move` /
    /// `_NET_WM_MOVERESIZE` drag. So the focus question is asked once the
    /// pointer operation has returned, by `flush_pointer_refresh`, from every
    /// input path and from the loop turn in `main`.
    pub(crate) fn finish_pointer_drag(&mut self) {
        if self.pointer_drag.take().is_none() {
            return;
        }
        // A drag moves the desk, not the mouse: the shell relaid the window out
        // as the deltas arrived, and a pointer that did not move owes no motion
        // to re-hit-test for it. So the desk that settles under the pointer on
        // release is one the pointer's focus has never seen, and the next thing
        // to look at it would be the next move of the hand. Ask for that
        // question now, and run it through the one call every other stack
        // change uses — it also runs the capture policy, so a window whose
        // keyboard went elsewhere during the gesture cannot keep a lock nothing
        // else would end.
        self.pointer_refresh_pending = true;
        self.notify(&viewport_ipc::Event::ShellCommand {
            command: "layout.drag.end".to_owned(),
            args: Vec::new(),
        });
    }

    /// Run a pointer focus refresh deferred by [`Self::finish_pointer_drag`].
    ///
    /// Safe anywhere no `PointerHandle` call is on the stack. Flushed after
    /// each input event, after each injected pointer operation, and once per
    /// event-loop turn so a drag that ended from a protocol handler or a timer
    /// still re-aims the pointer on the same turn.
    pub(crate) fn flush_pointer_refresh(&mut self) {
        if !std::mem::take(&mut self.pointer_refresh_pending) {
            return;
        }
        let _ = self.refresh_pointer_focus();
    }
}

/// Where a directional focus would go, if anywhere.
///
/// The whole of the decision, split out of `focus_direction` so that
/// `binding_will_act` answers the same question `auto_consuming+` asks instead
/// of a second copy of it: a prediction that drifts from the dispatcher either
/// swallows a key that did nothing, or gives the key to the client *and* moves
/// the focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusMove {
    /// A window, named by its view.
    View(u32),
    /// The shell, which knows where the neighbouring output is even when it is
    /// empty.
    Shell,
    /// Nowhere: the edge of the layout, or a target that is not a direction.
    Nothing,
}

impl ViewportState {
    /// Move focus to the neighbouring window, or step through them.
    ///
    /// Falls back to the shell when there is no window that way: in sway a
    /// directional focus with nothing there moves to the monitor in that
    /// direction even when it is empty, and only the shell knows which output
    /// is active (`src/xdg_shell.c:1052`). Which of the three happens is
    /// decided by `focus_move`.
    fn focus_direction(&mut self, target: &str) {
        use crate::focus::Direction;

        match self.focus_move(target) {
            FocusMove::View(id) => crate::apply::focus_view(self, id),
            FocusMove::Shell => {
                let event = viewport_ipc::Event::ShellCommand {
                    command: "output.focus".to_owned(),
                    args: vec![target.to_owned()],
                };
                self.notify(&event);
            }
            FocusMove::Nothing => {
                // `next`, `prev` and every direction are answers; anything
                // else is a config error, and one worth saying rather than
                // swallowing as a dead key.
                if target != "next" && target != "prev" && Direction::parse(target).is_none() {
                    tracing::warn!("unknown focus direction {target:?}");
                }
            }
        }
    }

    /// Where a directional focus would go, if anywhere.
    ///
    /// The candidate walk is the same one the dispatcher has always made: the
    /// windows the shell has mapped, made visible and placed, in the space's
    /// own geometry, with `nearest` choosing among them. `next`/`prev` are the
    /// shell's own order and wrap, so they answer whenever any window is
    /// visible — even with nothing focused, which is what `step` says too.
    fn focus_move(&self, target: &str) -> FocusMove {
        use crate::focus::{self, Candidate, Direction};

        if target == "next" || target == "prev" {
            let ids: Vec<u32> = self
                .views
                .iter()
                .filter(|v| v.mapped && v.visible)
                .map(|v| v.id)
                .collect();
            let current = (self.focused != NO_VIEW).then_some(self.focused);
            return match focus::step(&ids, current, target == "next") {
                Some(id) => FocusMove::View(id),
                None => FocusMove::Nothing,
            };
        }

        let Some(direction) = Direction::parse(target) else {
            return FocusMove::Nothing;
        };

        let candidates: Vec<Candidate> = self
            .views
            .iter()
            .filter(|v| v.mapped && v.visible && v.placed)
            .filter_map(|v| {
                self.space
                    .element_geometry(&v.window)
                    .map(|rect| Candidate { id: v.id, rect })
            })
            .collect();
        let from = candidates.iter().find(|c| c.id == self.focused).copied();

        if let Some(id) = focus::nearest(&candidates, from, direction) {
            return FocusMove::View(id);
        }

        // Nothing that way. Hand the direction to the shell rather than doing
        // nothing, so the focus moves to the next monitor even if it is empty.
        //
        // Unless that was turned off, in which case the edge of the monitor is
        // where directional focus stops and the keypress does nothing — which
        // is the point, rather than an omission.
        if self.config.focus_crosses_outputs {
            FocusMove::Shell
        } else {
            FocusMove::Nothing
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickFocus {
    /// Leave keyboard focus untouched (e.g. clicking a non-interactive layer panel).
    Keep,
    /// Focus the Top/Overlay layer surface under the pointer.
    TopLayer,
    /// Focus the Bottom/Background layer surface under the pointer.
    BottomLayer,
    /// Raise and focus the toplevel window under the pointer.
    Window,
    /// Clear view focus and hand keyboard focus to the shell page.
    Shell,
}

fn click_focus_target(
    top_layer: Option<smithay::wayland::shell::wlr_layer::KeyboardInteractivity>,
    on_overlay: bool,
    overview: bool,
    window_under: bool,
    bottom_layer: Option<smithay::wayland::shell::wlr_layer::KeyboardInteractivity>,
) -> ClickFocus {
    use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;

    if let Some(interactivity) = top_layer {
        return match interactivity {
            KeyboardInteractivity::OnDemand | KeyboardInteractivity::Exclusive => {
                ClickFocus::TopLayer
            }
            KeyboardInteractivity::None => ClickFocus::Keep,
        };
    }
    if overview || on_overlay {
        return ClickFocus::Shell;
    }
    if window_under {
        return ClickFocus::Window;
    }
    if matches!(
        bottom_layer,
        Some(KeyboardInteractivity::OnDemand | KeyboardInteractivity::Exclusive)
    ) {
        return ClickFocus::BottomLayer;
    }
    ClickFocus::Shell
}

/// What a key means to the screen-share chooser, if anything.
///
/// Split out of the key filter so the mapping — which is the whole of the
/// chooser's keyboard handling — can be checked without a compositor, and so
/// that the *order* of the gates above it is the only thing left to get wrong
/// there. `None` means the chooser does not use the key; it is still swallowed,
/// which is what makes the chooser own the keyboard.
fn picker_pick(keysym: Keysym) -> Option<Pick> {
    match keysym {
        Keysym::Escape => Some(Pick::Cancel),
        Keysym::Return | Keysym::KP_Enter | Keysym::space => Some(Pick::Confirm),
        Keysym::Up | Keysym::k => Some(Pick::Step(-1)),
        Keysym::Down | Keysym::j | Keysym::Tab => Some(Pick::Step(1)),
        _ => None,
    }
}

/// Whether a matched `release+` key binding is permitted to run.
///
/// Release bindings obey the same picker and keyboard-shortcut-inhibitor gates
/// as press bindings: nothing fires behind an active picker, and an inhibited
/// client only yields to bindings marked `dont_inhibit+`.
fn allow_release_binding(picker_open: bool, inhibited: bool, dont_inhibit: bool) -> bool {
    !picker_open && (!inhibited || dont_inhibit)
}

/// Whether a matched `release+` binding may swallow the release.
///
/// Only when the compositor kept the press. A release the client saw go down
/// has to reach it, or the key repeats for ever and a pointer button stays
/// down; a page's key is the same problem one step further away. A
/// `non_consuming+` binding never takes it. A `release+` binding still
/// *runs* in every one of those cases — the press it pairs with is its own
/// record — it just cannot keep the release from whoever saw the press.
fn release_binding_takes(taken: bool, web: bool, non_consuming: bool) -> bool {
    taken && !web && !non_consuming
}

/// Whether a matched `repeating+` binding suppresses the press and its
/// matching release from the focused client.
///
/// A `repeating+non_consuming+` binding forwards the key press to the client,
/// so it must not record the key in `suppressed_keys` (which would swallow the
/// release and leave the key stuck down).
fn should_suppress_repeating_press(non_consuming: bool) -> bool {
    !non_consuming
}

fn sanitize_scroll_factor(factor: Option<f64>) -> f64 {
    factor
        .filter(|factor| factor.is_finite() && *factor != 0.0 && (*factor as f32).is_finite())
        .unwrap_or(1.0)
}

fn scale_axis_amount(raw: f64, factor: f64) -> f64 {
    let scaled = raw * factor;
    if scaled.is_finite() {
        scaled
    } else {
        0.0
    }
}

fn scale_discrete_steps(
    amount_v120: Option<f64>,
    scaled_amount: f64,
    factor: f64,
    emulate_finger: bool,
) -> Option<i32> {
    if let Some(value) = amount_v120 {
        let scaled = value * factor;
        return scaled
            .is_finite()
            .then(|| crate::render::clamp_f64_i32(scaled.round()));
    }
    emulate_finger
        .then(|| {
            let scaled = scaled_amount * 120.0 / 15.0;
            scaled
                .is_finite()
                .then(|| crate::render::clamp_f64_i32(scaled.round()))
        })
        .flatten()
}

/// Map a Wayland/libinput vertical axis delta to a scroll-wheel binding direction.
///
/// In Wayland (`wl_pointer.axis`) and libinput, negative vertical values scroll
/// up (away from the hand) and positive values scroll down (toward the hand).
fn wheel_direction(vertical: f64) -> Option<crate::binding::Wheel> {
    if !vertical.is_finite() {
        return None;
    }
    if vertical < 0.0 {
        Some(crate::binding::Wheel::Up)
    } else if vertical > 0.0 {
        Some(crate::binding::Wheel::Down)
    } else {
        None
    }
}

/// Keys from a virtual keyboard, given the same reading as keys from a real
/// one.
///
/// Upstream hands these through the regular input path now — requests arrive
/// as ordinary `InputEvent`s from a device on the seat, and the keycodes only
/// mean anything under the keymap the client uploaded — so this is the shape
/// upstream's own example uses: put the device's keymap on the seat when one
/// arrives, hand the keys themselves to `process_input_event`, apply the
/// explicit modifier state, and put the seat's own keymap back when the
/// device goes. Every path a physical key takes — bindings, chords, the lock
/// floor, the chooser, shortcut inhibitors, forwarding to the focused client
/// — applies to these keys with no second copy of any of it.
///
/// Before the rework, the same need was answered by a hook of its own
/// (`virtual_keyboard_key`, in the fork) that repeated the lock floor, ran the
/// chooser again, and resolved both symbols by hand, because the keys never
/// went through the entry point above. Upstream's rework delivers them there,
/// so that hook and its duplicate are gone.
///
/// A physical key arriving in the middle of a virtual keyboard's lifetime
/// still reads under the device's keymap — upstream's example has the same
/// caveat and says a compositor should track which keymap the seat took and
/// restore it on the next physical key. The device's lifetime is the tracking
/// this has: what these sessions are is script-driven and short, and the
/// keymap goes back when the device does. A client that does not upload a
/// keymap (`no_keymap`) leaves the seat's alone and nothing here changes.
///
/// What upstream's example leaves to the compositor is what the rest of this
/// is: the keymap and modifier requests are the *seat's* — not one client's —
/// so they are refused outright while the session is locked (the lock screen's
/// password is read under them, and a client that remaps the keys or latches a
/// modifier chooses what that field reads), they are tracked per device so one
/// virtual keyboard going away does not take a sibling's keymap or its keys
/// with it, and a modifier set this way is passed on to the two readers a
/// physical modifier reaches — the remote clients on the seat, and the bar.
impl smithay::wayland::virtual_keyboard::VirtualKeyboardHandler for ViewportState {
    fn process_virtual_keyboard_event(
        &mut self,
        event: smithay::backend::input::InputEvent<
            smithay::wayland::virtual_keyboard::VirtualKeyboardBackend,
        >,
    ) {
        use smithay::backend::input::{Device as _, InputEvent};
        use smithay::wayland::virtual_keyboard::{
            VirtualKeyboardBackend, VirtualKeyboardSpecialEvent,
        };

        match event {
            InputEvent::DeviceAdded { device }
            | InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device }) => {
                // The client picked its keycodes out of the keymap it uploaded,
                // so that keymap has to be the seat's before any of them are
                // read. The seat's own is owed back when the last device that
                // needed one goes: it cannot be read out of the seat, so it is
                // re-applied from the configuration then.
                let Some(keymap) = device.keymap() else {
                    // `no_keymap`, or a device that had one and dropped it:
                    // its keycodes are read with whatever keymap the seat
                    // already has. With nothing else holding a keymap of its
                    // own, the seat owes the configured one — which is the one
                    // the client is now asking to share.
                    if self.virtual_keyboard_keymaps.remove(&device.id()) {
                        self.restore_virtual_keymap();
                    }
                    return;
                };
                // Behind a lock no client changes what the seat's keys mean:
                // the lock screen's password is typed under this keymap, and a
                // client that remaps it can make the field read something else
                // than the keys pressed. The same floor the key path applies to
                // grabs, for the same reason.
                if self.locked {
                    tracing::warn!(
                        device = %device.id(),
                        "virtual keyboard: keymap refused while locked"
                    );
                    return;
                }
                let Some(keyboard) = self.seat.get_keyboard() else {
                    return;
                };
                if let Err(err) = keyboard.set_keymap_from_keymap_file(self, keymap) {
                    // The seat still reads with whatever it had — which is this
                    // device's own earlier keymap if it had already put one
                    // there, so an older record stands.
                    tracing::warn!(?err, "virtual keyboard: keymap not applied");
                    return;
                }
                self.virtual_keyboard_keymaps.insert(device.id());
            }
            InputEvent::Keyboard { event } => {
                // The regular entry point, exactly as a physical key arrives.
                self.process_input_event::<VirtualKeyboardBackend>(InputEvent::Keyboard { event });
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            }) => {
                // The mask is the seat's, and it is absolute: a client setting
                // it can latch — or clear — Ctrl for everything else. Behind a
                // lock that is a say in what the password field reads, so it is
                // refused there as the keymap is.
                if self.locked {
                    tracing::warn!("virtual keyboard: modifiers refused while locked");
                    return;
                }
                let Some(keyboard) = self.seat.get_keyboard() else {
                    return;
                };
                keyboard.with_xkb_state(self, |mut context| {
                    context.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group)
                });
                // The two readers the physical path tells about a modifier
                // state it changed: a remote client composes its own keystrokes
                // against it, and the bar rides on Mod4 when it is set to
                // appear only while that is held.
                self.sync_eis_modifiers();
                self.sync_logo_held();
            }
            // Nothing is released here. Smithay emits the release of every
            // key this device still holds *before* it announces the removal
            // (see `VirtualKeyboardData::destroyed`), so those have already
            // run through the regular release path — the holds finished,
            // the page told, the client that saw the press given the
            // release. Sweeping the seat here would release every *other*
            // keyboard's keys as well: a sibling virtual keyboard's press,
            // or a physical key somebody is still holding down.
            //
            // The removal is the guard: only a device that actually held a
            // keymap of its own has anything to restore.
            InputEvent::DeviceRemoved { device }
                if self.virtual_keyboard_keymaps.remove(&device.id()) =>
            {
                self.restore_virtual_keymap();
            }
            _ => (),
        }
    }
}

/// Pointers from a `zwlr_virtual_pointer_v1` device: a client moving,
/// clicking and scrolling the seat's pointer as though a mouse were attached.
///
/// Smithay delivers these requests as ordinary `InputEvent`s for a device on
/// the seat, so they are handed straight to `process_input_event` — the entry
/// point a physical mouse and the RemoteDesktop portal's libei pointer share.
/// Hit-testing, window drags and click-to-focus, pointer locks and
/// confinement, scroll factors and wheel bindings, the shell's own grabs and
/// user-action serials are therefore the paths everything else takes, with no
/// second copy to drift.
///
/// Two policy differences from hardware, both the same as every other
/// synthetic-input path:
///
/// * The global is advertised only to native clients (`trusted_native`, in
///   `state.rs`): a sandboxed client asking for a synthetic mouse is asking to
///   act outside the box the user put it in, exactly as with virtual-keyboard
///   and data-control.
/// * A locked session refuses every synthetic pointer event. The control
///   socket's `input.*` requests and libei input are refused behind a lock
///   screen for the same reason — a tool driving the desk from outside is not
///   the person at the keyboard, and must not be able to click what the lock
///   screen is covering. Device lifecycle (a pointer appearing or going away)
///   is bookkeeping rather than input and still runs, so a client that
///   disconnects while locked leaves no cached settings or stale press record
///   behind.
impl smithay::wayland::virtual_pointer::VirtualPointerHandler for ViewportState {
    fn process_virtual_pointer_event(
        &mut self,
        event: smithay::backend::input::InputEvent<
            smithay::wayland::virtual_pointer::VirtualPointerBackend,
        >,
    ) {
        use smithay::backend::input::InputEvent;
        use smithay::wayland::virtual_pointer::VirtualPointerBackend;

        if self.locked
            && !matches!(
                &event,
                InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
            )
        {
            tracing::debug!("virtual pointer: event refused while locked");
            return;
        }
        self.process_input_event::<VirtualPointerBackend>(event);
    }
}

impl ViewportState {
    /// Put the configured keymap back once no virtual keyboard needs its own.
    ///
    /// A seat's keymap cannot be read back out, so "the one before" is a
    /// re-apply of what the config file describes (`restore_keyboard_keymap`).
    /// Only when the last keymap-owning device has gone: while one is still
    /// there, its keycodes only mean anything under the keymap it uploaded, and
    /// taking that away would leave a sibling typing the wrong letters for the
    /// rest of its life.
    ///
    /// The keymap is recompiled on the seat's existing keyboard rather than by
    /// replacing the keyboard. Replacing it gave the new keyboard no focus, so
    /// a typing tool going away (Voxtype's `wtype`, which uploads a keymap of
    /// its own) took the keyboard away from the window it had just typed into:
    /// the next shell commit found the seat idle and `focus_shell_if_idle`
    /// focused another window.
    fn restore_virtual_keymap(&mut self) {
        if self.virtual_keyboard_keymaps.is_empty() {
            self.restore_keyboard_keymap();
        }
    }
}

impl ViewportState {
    /// Whether a point survives the hover test's inset of a window's box.
    ///
    /// `bbox` is in space coordinates and `pos` in the same, both logical —
    /// `element_bbox` is where `window_under` itself takes the box from, and
    /// that walk's test is against the *raw* pointer position, so this one is
    /// too: an inset that moved in a scaled frame would not agree with what
    /// `window_under` just accepted. Negative shrinks are refused at the
    /// config and runtime boundaries, and the caller passes a positive one
    /// only — a zero or negative here would be an inset of nothing or an
    /// outward one, neither of which this gate should ever ask for.
    ///
    /// A pure function so the arithmetic — the part that decides when the
    /// keyboard moves under the pointer — is checkable without a `Space`, a
    /// window or a client, like `unscale_about` in state.rs before it.
    fn inside_shrunk(bbox: Rectangle<i32, Logical>, pos: Point<f64, Logical>, shrink: f64) -> bool {
        let bbox = bbox.to_f64();
        // A box inset past its own middle is empty rather than inside-out:
        // the strips would cross and no point would be inside both, so the
        // test just fails and the hover answers "not yet arrived".
        let left = bbox.loc.x + shrink;
        let right = bbox.loc.x + bbox.size.w - shrink;
        let top = bbox.loc.y + shrink;
        let bottom = bbox.loc.y + bbox.size.h - shrink;
        if right < left || bottom < top {
            return false;
        }
        // Half-open on the right and bottom edges, as `Rectangle::contains`
        // is, so a pointer on the shared edge of two side-by-side windows
        // answers one of them rather than both or neither.
        pos.x >= left && pos.x < right && pos.y >= top && pos.y < bottom
    }
}

/// `zwp_text_input_v3`'s `enable`/`disable`, as a callback at last.
///
/// The doc comment on `sync_osk_wanted` below said a dedicated callback would
/// close the small remaining gap and was not worth adding to a vendored fork.
/// Upstream grew the hook instead, so both edges run the same read now — at
/// the commit that applies the client's `enable` or `disable`, rather than
/// waiting for the next repaint or focus change. The two poll sites stay:
/// they cost nothing when nothing changed, and the focus one also catches a
/// field that was enabled before its window had focus, which is not an
/// activation.
impl smithay::wayland::text_input::TextInputActivation for ViewportState {
    fn activated(
        &mut self,
        _content_type: Option<(
            smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::ContentHint,
            smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::ContentPurpose,
        )>,
    ) {
        self.sync_osk_wanted();
    }

    fn deactivated(&mut self) {
        self.sync_osk_wanted();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modifiers(ctrl: bool, alt: bool) -> ModifiersState {
        ModifiersState {
            ctrl,
            alt,
            ..Default::default()
        }
    }

    #[test]
    fn every_vt_switch_keysym_maps_to_its_number() {
        // xkb emits these only when Ctrl+Alt is held, so no modifier check is
        // needed — but the arithmetic has to be right or Ctrl+Alt+F3 switches
        // to the wrong terminal.
        for vt in 1..=12i32 {
            let raw = keysyms::KEY_XF86Switch_VT_1 + (vt as u32 - 1);
            assert_eq!(
                shortcut(&modifiers(false, false), Keysym::new(raw)),
                Some(Action::SwitchVt(vt)),
                "VT {vt}"
            );
        }
    }

    #[test]
    fn quit_needs_both_modifiers() {
        // Backspace alone is a key clients need. Swallowing it would make
        // every text field in every application unusable.
        let backspace = Keysym::new(keysyms::KEY_BackSpace);
        assert_eq!(shortcut(&modifiers(false, false), backspace), None);
        assert_eq!(shortcut(&modifiers(true, false), backspace), None);
        assert_eq!(shortcut(&modifiers(false, true), backspace), None);
        assert_eq!(
            shortcut(&modifiers(true, true), backspace),
            Some(Action::Quit)
        );
    }

    /// A press on what the shell drew in front is a click on it, not a gesture
    /// through it.
    ///
    /// The bar under `auto` is on screen only while Mod4 is held, so every
    /// click it can ever receive arrives with the gesture modifier down. Taken
    /// for a gesture, the workspace pills and the window titles in the taskbar
    /// do nothing at all — and with no window under the pointer it was not
    /// even a window drag that ate them, it was the pan.
    #[test]
    fn a_press_on_the_shells_own_furniture_is_not_a_gesture() {
        // Mod4 and a button, over the desktop: the gesture, as before.
        assert!(starts_gesture(true, false, false, true, BTN_LEFT));
        assert!(starts_gesture(true, false, false, true, BTN_RIGHT));

        // The same press over the bar, a notification or the chooser.
        assert!(!starts_gesture(true, false, true, true, BTN_LEFT));
        assert!(
            !starts_gesture(true, false, true, true, BTN_RIGHT),
            "the right button is a resize, and resizing the bar is nothing"
        );

        // And the rest of the rule, unchanged: a release starts nothing, a
        // grab already running owns the button, the modifier is required, and
        // only the two buttons a gesture is drawn on count.
        assert!(!starts_gesture(false, false, false, true, BTN_LEFT));
        assert!(!starts_gesture(true, true, false, true, BTN_LEFT));
        assert!(!starts_gesture(true, false, false, false, BTN_LEFT));
        assert!(!starts_gesture(true, false, false, true, 0x112));
    }

    /// A resize takes hold of the corner nearest the press, rather than the
    /// bottom right one whatever the hand is on.
    ///
    /// The whole window is the handle here — there is no border to aim at —
    /// so every point in it has to name a corner, and the halves of the window
    /// are how it does. What that fixes is a drag on the left edge of a window
    /// moving its right edge instead.
    #[test]
    fn a_resize_takes_the_corner_nearest_the_press() {
        let window = Rectangle::new((100, 200).into(), (400, 300).into());
        let at = |x: f64, y: f64| resize_edges((x, y).into(), window);

        assert_eq!(at(120.0, 220.0), (true, true), "top left");
        assert_eq!(at(480.0, 220.0), (false, true), "top right");
        assert_eq!(at(120.0, 480.0), (true, false), "bottom left");
        assert_eq!(at(480.0, 480.0), (false, false), "bottom right");

        // The middle belongs to the bottom right, which is where a resize has
        // always pulled from and what the wire spells with no corner at all.
        assert_eq!(at(300.0, 350.0), (false, false), "dead centre");
        assert_eq!(edge_name(at(300.0, 350.0)), "bottom-right");
        assert_eq!(edge_name(at(120.0, 220.0)), "top-left");
    }

    /// Mod4 and the left button moves a window; the right one resizes it. What
    /// happens in between is the part that had no answer: the other button
    /// pressed mid-drag restarted the drag as the other kind, and its release
    /// ended a drag whose own button was still held.
    #[test]
    fn a_drag_belongs_to_the_button_that_started_it() {
        assert_eq!(drag_effect(None, BTN_LEFT, true), DragEffect::Free);
        assert_eq!(drag_effect(None, BTN_LEFT, false), DragEffect::Free);

        // The other button, pressed and released, while the first is held.
        assert_eq!(
            drag_effect(Some(BTN_LEFT), BTN_RIGHT, true),
            DragEffect::Swallow
        );
        assert_eq!(
            drag_effect(Some(BTN_LEFT), BTN_RIGHT, false),
            DragEffect::Swallow
        );

        // A press of the drag's own button is not a second drag either.
        assert_eq!(
            drag_effect(Some(BTN_LEFT), BTN_LEFT, true),
            DragEffect::Swallow
        );

        // Only its release ends it.
        assert_eq!(
            drag_effect(Some(BTN_LEFT), BTN_LEFT, false),
            DragEffect::End
        );
        assert_eq!(
            drag_effect(Some(BTN_RIGHT), BTN_RIGHT, false),
            DragEffect::End
        );
    }

    /// A release a running drag swallows still closes the records its press
    /// opened. The release goes nowhere — the drag owns the button — but the
    /// next ordinary press of that button must not have its own release taken
    /// by a decision nobody is waiting for any more.
    #[test]
    fn a_swallowed_release_closes_the_buttons_records() {
        let button = 0x9f01;
        let other = BTN_LEFT;
        let mut pending_click = std::collections::HashMap::new();
        pending_click.insert(
            button,
            (
                crate::binding::Action::Close,
                Point::from((10.0, 20.0)),
                true,
            ),
        );
        pending_click.insert(
            other,
            (crate::binding::Action::Exit, Point::from((0.0, 0.0)), false),
        );
        let mut shell_grabbed_buttons = vec![
            ShellGrab {
                button: other,
                press: Point::from((0.0, 0.0)),
            },
            ShellGrab {
                button,
                press: Point::from((10.0, 20.0)),
            },
        ];
        let mut bookkeeping = InputBookkeeping::default();
        bookkeeping.suppress_button(button);
        bookkeeping.suppress_button(other);

        discard_button_records(
            &mut pending_click,
            &mut shell_grabbed_buttons,
            &mut bookkeeping,
            button,
        );

        assert!(!pending_click.contains_key(&button));
        assert!(!shell_grabbed_buttons
            .iter()
            .any(|grab| grab.button == button));
        assert!(
            !bookkeeping.release_suppressed(button),
            "the press suppression is consumed, exactly once"
        );
        // Another button's records are somebody else's to close.
        assert!(pending_click.contains_key(&other));
        assert!(shell_grabbed_buttons
            .iter()
            .any(|grab| grab.button == other));
        assert!(
            bookkeeping.release_suppressed(other),
            "and its suppression is left alone"
        );
    }

    #[test]
    fn the_page_only_gets_a_release_for_a_press_it_saw() {
        // Pressed over the shell, released over the shell.
        assert!(shell_gets_button(false, true, true));
        assert!(shell_gets_button(true, true, false));

        // Pressed over the shell, dragged onto a window, released there: the
        // grab holds, the way it does for a client.
        assert!(shell_gets_button(true, false, false));

        // Pressed over a window, dragged onto the shell, released there. The
        // press was never the page's, so neither is this.
        assert!(!shell_gets_button(false, true, false));

        // And an ordinary click on a window is not the page's either.
        assert!(!shell_gets_button(false, false, true));
    }

    /// The shell is handed the keycode the key handle reports, exactly.
    ///
    /// `KeysymHandle::raw_code()` is already an X11-style keycode — smithay's
    /// libinput backend builds it as `key() + 8` from evdev's number, and the
    /// file's own `inject_keysym` undoes the same offset on the way back — so
    /// the construction sites pass it verbatim. Adding eight there (the
    /// mistake this replaces) sent the page evdev plus *sixteen*: every key
    /// named the wrong physical key, with the keysym beside it right to hide
    /// it. `u32::MAX` is `inject_key`'s deliberate `saturating_add(8)`
    /// passthrough from `Request::InputKey`, and the second offset overflowed
    /// on it — a debug-build panic in the user's desktop session.
    #[test]
    fn the_shell_gets_the_raw_keycode_verbatim() {
        let evdev = 30u32; // KEY_A's number in evdev's table.
        let x11 = evdev + 8;
        let key = web_key(x11, keysyms::KEY_a, true, 0, 0);
        assert_eq!(key.keycode, x11, "X keycode in, X keycode out");
        // The round trip `inject_keysym` relies on: what arrives is what
        // `saturating_sub(8)` turns back into evdev's number.
        assert_eq!(key.keycode.saturating_sub(8), evdev);
        // No arithmetic, no overflow at the top of the range.
        let top = web_key(u32::MAX, 0, false, 0, 0);
        assert_eq!(top.keycode, u32::MAX);
    }

    /// A shifted key pairs by the symbol on the key, not by what the
    /// modifiers made of it.
    ///
    /// A virtual keyboard client sets its own modifiers: press Shift+G, let
    /// Shift go, release g. Keyed by the modified symbol the release searches
    /// for `g` in a set holding `G`, never finds it, and leaves the press
    /// behind to swallow somebody's later `g` — and the focused client gets a
    /// release it never saw go down.
    /// A key handed to the page comes back to the page even after a click
    /// moved focus to a window.
    ///
    /// The release used to decide by the focus at release time, so pressing a
    /// page-bound key, clicking a window while holding it and letting go
    /// swallowed the key-up and left the page's own key state latched.
    #[test]
    fn a_page_key_releases_to_the_page_after_focus_moves() {
        let mut bookkeeping = InputBookkeeping::default();
        let sym = Keysym::new(keysyms::KEY_a);
        assert!(
            !bookkeeping.release_web_key(sym),
            "nothing was handed to the page yet"
        );

        bookkeeping.remember_web_key(sym, 38);
        // A duplicate record must not make one release count for two.
        bookkeeping.remember_web_key(sym, 38);
        assert!(
            bookkeeping.release_web_key(sym),
            "the release must go to the page that saw the press"
        );
        assert!(!bookkeeping.release_web_key(sym), "one release per press");
    }

    /// The record a vanished keyboard's sweep pairs by.
    ///
    /// No handle survives the device, so the page's release has to come from
    /// what the press recorded: the symbol it paired by and the keycode it
    /// sent. Draining takes everything, so no table entry outlives the device
    /// to swallow somebody else's release later.
    #[test]
    fn a_page_keys_record_names_the_keycode_the_press_sent() {
        let mut bookkeeping = InputBookkeeping::default();
        bookkeeping.remember_web_key(Keysym::new(keysyms::KEY_a), 38);
        bookkeeping.remember_web_key(Keysym::new(keysyms::KEY_b), 56);
        let held = bookkeeping.drain_web_keys();
        assert_eq!(held, vec![(keysyms::KEY_a, 38), (keysyms::KEY_b, 56)]);
        assert!(
            bookkeeping.drain_web_keys().is_empty(),
            "the sweep leaves nothing behind"
        );
    }

    /// The release half of a hold runs whichever path the release arrives on.
    ///
    /// A libei client that disconnects mid-chord releases through
    /// `release_injected_key`, not through the physical key path. Before this
    /// helper it cancelled neither a `repeating+` timer nor a held global
    /// shortcut, so a remote push-to-talk key repeated for ever.
    #[test]
    fn a_release_ends_a_hold_and_announces_the_shortcut() {
        let mut long_press = std::collections::HashMap::new();
        long_press.insert(keysyms::KEY_v, crate::binding::Action::Close);
        let mut repeating = std::collections::HashMap::new();
        repeating.insert(keysyms::KEY_v, crate::binding::Action::Close);
        let fired = crate::shortcuts::Fired {
            session: zbus::OwnedObjectPath::try_from("/org/example/session").unwrap(),
            id: "push-to-talk".to_owned(),
        };
        let mut held = vec![(keysyms::KEY_v, fired.clone())];
        let mut announced = Vec::new();

        assert!(finish_key_hold(
            keysyms::KEY_v,
            &mut long_press,
            &mut repeating,
            &mut held,
            &mut announced
        ));
        assert!(long_press.is_empty(), "the long-press timer must not fire");
        assert!(repeating.is_empty(), "the repeat timer must stop");
        assert!(held.is_empty());
        assert_eq!(announced, vec![(false, fired)]);

        // A key with no shortcut cancels its holds and announces nothing.
        let mut long_press = std::collections::HashMap::new();
        long_press.insert(keysyms::KEY_b, crate::binding::Action::Close);
        assert!(!finish_key_hold(
            keysyms::KEY_b,
            &mut long_press,
            &mut std::collections::HashMap::new(),
            &mut Vec::new(),
            &mut Vec::new(),
        ));
        assert!(long_press.is_empty());
    }

    #[test]
    fn a_release_takes_the_press_it_pairs_with() {
        // The pairing symbol is smithay's now — a virtual key goes through
        // the physical path — but the press a pair leaves behind is still
        // this side's to hold and take.
        let lower = Keysym::new(keysyms::KEY_g);
        let upper = Keysym::new(keysyms::KEY_G);

        let mut suppressed = vec![lower];
        assert!(
            take_suppressed(&mut suppressed, lower),
            "the release must find the press it pairs with"
        );
        assert!(suppressed.is_empty());
        assert!(!take_suppressed(&mut suppressed, upper));
    }

    #[test]
    fn ordinary_keys_are_left_alone() {
        // The compositor keeps two chords and forwards everything else; a
        // greedy match here would be invisible until an application lost a
        // keystroke.
        for raw in [
            keysyms::KEY_a,
            keysyms::KEY_Return,
            keysyms::KEY_F1,
            keysyms::KEY_Tab,
            keysyms::KEY_space,
        ] {
            assert_eq!(shortcut(&modifiers(true, true), Keysym::new(raw)), None);
        }
    }

    /// The box every shrink test uses: a window at (100, 50), 200 by 100.
    fn inset_box() -> Rectangle<i32, Logical> {
        Rectangle::from_extremities((100, 50), (300, 150))
    }

    fn inset_at(x: f64, y: f64) -> Point<f64, Logical> {
        (x, y).into()
    }

    #[test]
    fn a_point_well_inside_survives_the_shrink() {
        // 10px off each edge of the 200x100 box: comfortably inside even
        // with 10px taken off every side.
        assert!(ViewportState::inside_shrunk(
            inset_box(),
            inset_at(110.0, 60.0),
            10.0
        ));
        assert!(ViewportState::inside_shrunk(
            inset_box(),
            inset_at(289.0, 139.0),
            10.0
        ));
    }

    #[test]
    fn a_point_in_the_margin_strip_is_outside() {
        // The original corners are the strips a shrink is meant to keep
        // out — a decoration or shadow lives there.
        assert!(!ViewportState::inside_shrunk(
            inset_box(),
            inset_at(105.0, 55.0),
            10.0
        ));
        assert!(!ViewportState::inside_shrunk(
            inset_box(),
            inset_at(295.0, 145.0),
            10.0
        ));
        // Ten pixels in is the boundary itself; the right edge is
        // half-open, so a point exactly on it is outside.
        assert!(!ViewportState::inside_shrunk(
            inset_box(),
            inset_at(290.0, 100.0),
            10.0
        ));
    }

    #[test]
    fn a_zero_shrink_accepts_the_whole_box() {
        // The edges themselves behave as `Rectangle::contains` does — the
        // top-left corner in, the far edges out.
        assert!(ViewportState::inside_shrunk(
            inset_box(),
            inset_at(100.0, 50.0),
            0.0
        ));
        assert!(ViewportState::inside_shrunk(
            inset_box(),
            inset_at(150.0, 100.0),
            0.0
        ));
        assert!(!ViewportState::inside_shrunk(
            inset_box(),
            inset_at(300.0, 100.0),
            0.0
        ));
        assert!(!ViewportState::inside_shrunk(
            inset_box(),
            inset_at(150.0, 150.0),
            0.0
        ));
    }

    #[test]
    fn a_shrink_bigger_than_half_the_box_empties_it() {
        // 200 wide inset 100 from each side leaves no point inside; the
        // strips cross rather than the box turning inside-out.
        assert!(!ViewportState::inside_shrunk(
            inset_box(),
            inset_at(200.0, 100.0),
            100.0
        ));
    }

    #[test]
    fn clicks_on_layer_surfaces_respect_keyboard_interactivity_and_do_not_pierce() {
        use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;

        // Top/Overlay layer surfaces intercept clicks before windows or shell overlays.
        assert_eq!(
            click_focus_target(
                Some(KeyboardInteractivity::Exclusive),
                false,
                false,
                true,
                None
            ),
            ClickFocus::TopLayer
        );
        assert_eq!(
            click_focus_target(
                Some(KeyboardInteractivity::OnDemand),
                false,
                false,
                true,
                None
            ),
            ClickFocus::TopLayer
        );
        assert_eq!(
            click_focus_target(Some(KeyboardInteractivity::None), false, false, true, None),
            ClickFocus::Keep
        );
        // Without a Top/Overlay layer, shell overlays and overview win over windows.
        assert_eq!(
            click_focus_target(None, true, false, true, None),
            ClickFocus::Shell
        );
        assert_eq!(
            click_focus_target(None, false, true, true, None),
            ClickFocus::Shell
        );
        // Otherwise a window wins, or an interactive Bottom/Background layer when empty.
        assert_eq!(
            click_focus_target(
                None,
                false,
                false,
                true,
                Some(KeyboardInteractivity::OnDemand)
            ),
            ClickFocus::Window
        );
        assert_eq!(
            click_focus_target(
                None,
                false,
                false,
                false,
                Some(KeyboardInteractivity::OnDemand)
            ),
            ClickFocus::BottomLayer
        );
        assert_eq!(
            click_focus_target(None, false, false, false, Some(KeyboardInteractivity::None)),
            ClickFocus::Shell
        );
    }

    #[test]
    fn release_bindings_respect_picker_and_shortcut_inhibitors() {
        assert!(!allow_release_binding(true, false, false));
        assert!(!allow_release_binding(true, false, true));
        assert!(!allow_release_binding(false, true, false));
        assert!(allow_release_binding(false, true, true));
        assert!(allow_release_binding(false, false, false));
    }

    /// A `release+` binding may only swallow a release whose press the client
    /// never saw.
    ///
    /// Swallowing an ordinary release left the client with a key that was
    /// physically up and repeating, and every later press of the same chord
    /// firing its press half into the same latch. The page's own release is
    /// the same problem across the bridge, and `non_consuming+` promises the
    /// release through whatever else the binding does.
    #[test]
    fn a_consuming_release_only_takes_a_press_the_client_never_saw() {
        assert!(
            release_binding_takes(true, false, false),
            "the compositor kept the press, so it may keep the release"
        );
        assert!(
            !release_binding_takes(false, false, false),
            "the client saw the press and has to see the release"
        );
        assert!(
            !release_binding_takes(false, true, false),
            "the page saw the press and has to see the release"
        );
        // Both can be true — a page-bound press is also on `suppressed_keys`
        // for its release — and the page's release still wins.
        assert!(!release_binding_takes(true, true, false));
        assert!(
            !release_binding_takes(true, false, true),
            "non_consuming+ never takes the release"
        );
    }

    /// The chooser's keys, and that the rest are swallowed rather than leaked.
    ///
    /// Enter confirms and Escape cancels: the two a consent dialog cannot be
    /// answered without. Everything else is `None`, which the caller turns
    /// into a swallow — the chooser owns the keyboard while it is up, and a
    /// key that fell through would go to whatever was focused before the share
    /// was asked for.
    #[test]
    fn the_chooser_confirms_and_cancels_and_swallows_the_rest() {
        assert_eq!(picker_pick(Keysym::Escape), Some(Pick::Cancel));
        assert_eq!(picker_pick(Keysym::Return), Some(Pick::Confirm));
        assert_eq!(picker_pick(Keysym::KP_Enter), Some(Pick::Confirm));
        assert_eq!(picker_pick(Keysym::space), Some(Pick::Confirm));
        assert_eq!(picker_pick(Keysym::Up), Some(Pick::Step(-1)));
        assert_eq!(picker_pick(Keysym::k), Some(Pick::Step(-1)));
        assert_eq!(picker_pick(Keysym::Down), Some(Pick::Step(1)));
        assert_eq!(picker_pick(Keysym::j), Some(Pick::Step(1)));
        assert_eq!(picker_pick(Keysym::Tab), Some(Pick::Step(1)));
        assert_eq!(picker_pick(Keysym::q), None, "swallowed, not sent on");
    }

    /// A shell grab belongs to one button, not to the shell in general.
    ///
    /// The press position is part of it: the release is delivered to the page
    /// that saw the press, so where the pointer was then is the only thing
    /// that can name that page once the hand has moved.
    #[test]
    fn a_shell_grab_is_per_button_and_keeps_where_the_press_landed() {
        let grabs = [ShellGrab {
            button: BTN_LEFT,
            press: Point::from((3.0, 4.0)),
        }];
        assert_eq!(
            shell_grab(&grabs, BTN_LEFT),
            Some(ShellGrab {
                button: BTN_LEFT,
                press: Point::from((3.0, 4.0)),
            })
        );
        assert!(
            shell_grab(&grabs, BTN_RIGHT).is_none(),
            "another button is the client's, whatever the shell is holding"
        );
        assert!(shell_grab(&[], BTN_LEFT).is_none());
    }

    #[test]
    fn repeating_non_consuming_binding_does_not_suppress_key_release() {
        assert!(!should_suppress_repeating_press(true));
        assert!(should_suppress_repeating_press(false));
    }

    #[test]
    fn vertical_axis_sign_maps_negative_to_wheel_up_and_positive_to_wheel_down() {
        assert_eq!(wheel_direction(-15.0), Some(crate::binding::Wheel::Up));
        assert_eq!(wheel_direction(15.0), Some(crate::binding::Wheel::Down));
        assert_eq!(wheel_direction(0.0), None);
        assert_eq!(wheel_direction(f64::NAN), None);
        assert_eq!(wheel_direction(f64::INFINITY), None);
        assert_eq!(wheel_direction(f64::NEG_INFINITY), None);
    }

    #[test]
    fn extreme_scroll_factor_never_overflows_axis_or_discrete_steps() {
        let factor = sanitize_scroll_factor(Some(1e308));
        assert_eq!(factor, 1.0);

        // Even with a valid huge factor, an overflowing raw*factor product stays finite (0.0)
        // and discrete steps are safely clamped or dropped rather than overflowing.
        assert_eq!(scale_axis_amount(15.0, 1e308), 0.0);
        assert_eq!(scale_discrete_steps(Some(120.0), 15.0, 1e308, false), None);
        assert_eq!(scale_discrete_steps(None, 1e300, 1.0, true), Some(i32::MAX));
    }

    /// A virtual keyboard's exit must not drop the seat's keyboard focus.
    ///
    /// Voxtype's `wtype` uploads a keymap of its own (so the seat is read
    /// under it for the length of the typing) and then disconnects. Restoring
    /// the configured keymap by adding a new keyboard left the replacement
    /// with no focus: the window that had just been typed into stopped
    /// receiving keys, and the shell's next commit saw an idle seat and handed
    /// the keyboard to the newest window. The restoration has to happen on the
    /// keyboard that is already there.
    #[test]
    fn restoring_the_keymap_after_a_virtual_keyboard_keeps_focus() {
        use crate::handlers::test_client::Harness;

        let mut h = Harness::new("vkb-focus");
        let (typed_into, ..) = h.create_and_map(300, 200, "typed-into");
        // A newer window for the idle floor to prefer if the focus is lost.
        let (newer, ..) = h.create_and_map(300, 200, "newer");
        assert_ne!(typed_into, newer);
        h.state
            .handle_request(viewport_ipc::Request::ViewFocus { id: typed_into });
        h.pump();

        let before = h
            .state
            .seat
            .get_keyboard()
            .expect("keyboard")
            .current_focus();
        assert!(
            before.as_ref().is_some_and(|focus| {
                h.state
                    .views
                    .find_by_surface(focus.surface())
                    .is_some_and(|view| view.id == typed_into)
            }),
            "the typed-into window must hold the keyboard first"
        );

        // What the virtual keyboard client leaves behind when it disconnects:
        // its device was the last one with a keymap, so the configured keymap
        // is owed back.
        h.state
            .virtual_keyboard_keymaps
            .insert("virtual-keyboard-1".to_owned());
        h.state.restore_virtual_keymap();
        h.pump();

        let after = h
            .state
            .seat
            .get_keyboard()
            .expect("keyboard")
            .current_focus();
        assert_eq!(
            after, before,
            "restoring the keymap must leave the keyboard on the window it was on"
        );
        assert_eq!(h.state.focused, typed_into);
    }

    /// What a shell-owned gesture does to the keyboard and to the pointer's
    /// idea of where it is, driven against a real client and a real desk.
    ///
    /// A Mod4 move or resize is the one gesture with no grab behind it: the
    /// compositor started it, so `pointer.is_grabbed()` is false and the press
    /// that began it was swallowed before the click path could see it. The
    /// hover path therefore has a drag to name for itself, and a test that
    /// names it has to be the whole desk — no unit of the gate is meaningful
    /// on its own.
    mod hover_focus_while_dragging {
        use crate::handlers::test_client::Harness;
        use crate::input::{ShellGrab, BTN_LEFT};
        use crate::state::{DragKind, PointerDrag};

        /// A 400x300 window at `x`, top-aligned.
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

        /// The state a Mod4 move leaves behind, with the pointer at `at`.
        fn dragging(id: u32, at: (f64, f64)) -> PointerDrag {
            PointerDrag {
                id,
                button: BTN_LEFT,
                kind: DragKind::Move,
                edges: (false, false),
                edge: None,
                last: at.into(),
                pending: (0.0, 0.0),
                sent: None,
                client_requested: false,
            }
        }

        #[test]
        fn hover_focus_does_not_follow_the_pointer_while_a_window_is_dragged() {
            // TMPDIR short enough for the harness's control socket is the
            // caller's business; the run passes TMPDIR=/tmp.
            let mut h = Harness::new("hover-drag");
            let (left, ..) = h.create_and_map(400, 300, "hover-left");
            let (right, ..) = h.create_and_map(400, 300, "hover-right");
            place(&mut h, left, 0);
            place(&mut h, right, 400);
            h.pump();
            h.state.follow_mouse = true;
            h.state.follow_mouse_threshold = 0.0;
            h.state
                .handle_request(viewport_ipc::Request::ViewFocus { id: left });
            h.pump();
            h.state.inject_pointer(200.0, 150.0);
            h.pump();
            assert_eq!(h.state.focused, left);

            // The hand is on the left window with Mod4 and the left button:
            // that press was swallowed by the gesture, so from here on only
            // the motion path can take the keyboard anywhere.
            h.state.pointer_drag = Some(dragging(left, (200.0, 150.0)));
            h.state.inject_pointer(600.0, 150.0);
            h.pump();
            assert_eq!(
                h.state.focused, left,
                "hover focus took the keyboard from the window being dragged"
            );

            // The gate is the gesture's, not the pointer's: released, hovering
            // the same window focuses it the way it always did.
            h.state.finish_pointer_drag();
            h.state.inject_pointer(610.0, 150.0);
            h.pump();
            assert_eq!(h.state.focused, right);
        }

        #[test]
        fn ending_a_drag_re_aims_the_pointer_at_what_is_under_it_now() {
            let mut h = Harness::new("drag-refresh");
            let (id, ..) = h.create_and_map(400, 300, "drag-refresh");
            place(&mut h, id, 100);
            h.pump();
            h.state
                .handle_request(viewport_ipc::Request::ViewFocus { id });
            h.pump();
            h.state.inject_pointer(200.0, 150.0);
            h.pump();
            assert!(
                h.client.pointer_pos.is_some(),
                "the pointer never landed on the window"
            );

            h.state.pointer_drag = Some(dragging(id, (200.0, 150.0)));
            // A drag moves the desk, not the mouse: the shell relaid the window
            // out from under a pointer that did not move, and nothing
            // re-hit-tests for that.
            place(&mut h, id, 800);
            h.pump();
            assert!(
                h.client.pointer_pos.is_some(),
                "the client was told the pointer left before the gesture ended"
            );

            h.state.finish_pointer_drag();
            h.pump();
            assert_eq!(
                h.client.pointer_pos, None,
                "the pointer still names a window the drag moved away from it"
            );
        }

        /// A VT switch takes every device away at once: libinput is suspended
        /// before any release still to come could be reported, so nothing
        /// that only a release closes may outlive the pause — the seat's held
        /// keys and modifiers, the `long_press+`/`repeating+` hold tables
        /// whose timers would otherwise fire off-VT, the compositor's drag,
        /// and the button records a lost release would leave pairing the
        /// next press. This is the device-removed sweep, for all devices.
        #[test]
        fn a_vt_switch_releases_keys_drags_and_holds() {
            use smithay::input::keyboard::keysyms;

            let mut h = Harness::new("vt-pause");
            let (id, ..) = h.create_and_map(400, 300, "vt-pause");
            place(&mut h, id, 100);
            h.pump();
            h.state
                .handle_request(viewport_ipc::Request::ViewFocus { id });
            h.pump();
            h.state.inject_pointer(200.0, 150.0);
            h.pump();

            // A key physically down (evdev 30 is KEY_A), both hold tables
            // armed against it, and a drag and its button records open.
            h.state.inject_key(30, true);
            h.pump();
            assert!(
                h.state
                    .seat
                    .get_keyboard()
                    .is_some_and(|kb| !kb.pressed_keys().is_empty()),
                "the press never reached the seat"
            );
            h.state
                .long_press_pending
                .insert(keysyms::KEY_a, crate::binding::Action::Close);
            h.state
                .repeating_held
                .insert(keysyms::KEY_a, crate::binding::Action::Close);
            h.state.shortcuts_held.push((
                keysyms::KEY_a,
                crate::shortcuts::Fired {
                    session: zbus::OwnedObjectPath::try_from("/org/example/session").unwrap(),
                    id: "push-to-talk".to_owned(),
                },
            ));
            h.state.pointer_drag = Some(dragging(id, (200.0, 150.0)));
            h.state.pending_click.insert(
                BTN_LEFT,
                (
                    crate::binding::Action::Close,
                    smithay::utils::Point::from((200.0, 150.0)),
                    false,
                ),
            );
            h.state.shell_grabbed_buttons.push(ShellGrab {
                button: BTN_LEFT,
                press: smithay::utils::Point::from((200.0, 150.0)),
            });
            h.state.input_bookkeeping.suppress_button(BTN_LEFT);

            h.state.on_session_paused();
            h.pump();

            assert!(
                h.state
                    .seat
                    .get_keyboard()
                    .is_some_and(|kb| kb.pressed_keys().is_empty()),
                "a key was left held in the seat across the VT switch"
            );
            assert!(
                h.state.long_press_pending.is_empty(),
                "the long-press timer would fire its binding off-VT"
            );
            assert!(
                h.state.repeating_held.is_empty(),
                "the repeat timer would keep firing off-VT"
            );
            assert!(
                h.state.shortcuts_held.is_empty(),
                "a held shortcut was never announced deactivated"
            );
            assert!(
                h.state.pointer_drag.is_none(),
                "the drag outlived the button that started it"
            );
            assert!(
                h.state.pending_click.is_empty(),
                "a stale click decision was left for the next release"
            );
            assert!(
                h.state.shell_grabbed_buttons.is_empty(),
                "the shell was left holding a button that is gone"
            );
            assert!(
                !h.state.input_bookkeeping.release_suppressed(BTN_LEFT),
                "the button suppression outlived the press it paired with"
            );
        }
    }

    /// A pointer button still held when the pointer vanishes must be let go
    /// of through the ordinary release path: the focused client and the shell
    /// page both saw the press, and nothing else is coming to end it.
    mod held_buttons {
        use crate::handlers::test_client::Harness;
        use crate::input::BTN_LEFT;

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        struct FakePointer;

        impl smithay::backend::input::Device for FakePointer {
            fn id(&self) -> String {
                "fake-pointer".into()
            }
            fn name(&self) -> String {
                "fake-pointer".into()
            }
            fn has_capability(
                &self,
                capability: smithay::backend::input::DeviceCapability,
            ) -> bool {
                capability == smithay::backend::input::DeviceCapability::Pointer
            }
            fn usb_id(&self) -> Option<(u32, u32)> {
                None
            }
            fn syspath(&self) -> Option<std::path::PathBuf> {
                None
            }
        }

        fn press_on_window(h: &mut Harness, tag: &str) -> u32 {
            let (id, ..) = h.create_and_map(400, 300, tag);
            h.layout(id, 400, 300, false);
            h.pump();
            h.state
                .handle_request(viewport_ipc::Request::ViewFocus { id });
            h.pump();
            h.state.inject_pointer(50.0, 50.0);
            h.pump();
            h.state.inject_button(BTN_LEFT, true);
            h.pump();
            assert_eq!(
                h.state.input_bookkeeping.pressed_pointer_buttons,
                vec![BTN_LEFT],
                "setup: the press must be held on the seat"
            );
            assert!(
                h.client.pointer_buttons.contains(&(BTN_LEFT, true)),
                "setup: the client must have seen the press"
            );
            id
        }

        #[test]
        fn a_vt_switch_releases_a_held_pointer_button() {
            let mut h = Harness::new("vt-button");
            press_on_window(&mut h, "vt-button");
            h.client.pointer_buttons.clear();

            h.state.on_session_paused();
            h.pump();

            assert!(
                h.state.input_bookkeeping.pressed_pointer_buttons.is_empty(),
                "the button stayed depressed on the seat across the VT switch"
            );
            assert!(
                h.client.pointer_buttons.contains(&(BTN_LEFT, false)),
                "the client never got the release for its press: {:?}",
                h.client.pointer_buttons
            );
        }

        #[test]
        fn removing_a_pointer_releases_a_held_pointer_button() {
            let mut h = Harness::new("removed-button");
            press_on_window(&mut h, "removed-button");
            h.client.pointer_buttons.clear();

            h.state.on_device_removed(FakePointer);
            h.pump();

            assert!(
                h.state.input_bookkeeping.pressed_pointer_buttons.is_empty(),
                "the button stayed depressed on the seat after its device was removed"
            );
            assert!(
                h.client.pointer_buttons.contains(&(BTN_LEFT, false)),
                "the client never got the release for its press: {:?}",
                h.client.pointer_buttons
            );
        }
    }

    /// `zwlr_virtual_pointer_manager_v1` wiring: advertised to native clients
    /// at the version Smithay binds, withheld from sandboxes, refused while
    /// locked, and routed into the seat's regular pointer path otherwise.
    mod virtual_pointer_tests {
        use crate::handlers::test_client::Harness;
        use crate::state::ClientState;
        use smithay::reexports::wayland_server::backend::ClientId;
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use wayland_client::backend::WaylandError;
        use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
        use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
        use wayland_protocols_wlr::virtual_pointer::v1::client::{
            zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
            zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
        };

        #[derive(Default)]
        struct VpClient {
            globals: Vec<(String, u32)>,
            seat: Option<wl_seat::WlSeat>,
            manager: Option<ZwlrVirtualPointerManagerV1>,
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for VpClient {
            fn event(
                state: &mut Self,
                registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _: &(),
                _: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } = event
                {
                    state.globals.push((interface.clone(), version));
                    match interface.as_str() {
                        "wl_seat" => {
                            state.seat = Some(registry.bind(name, version.min(5), qh, ()));
                        }
                        "zwlr_virtual_pointer_manager_v1" => {
                            state.manager = Some(registry.bind(name, version.min(2), qh, ()));
                        }
                        _ => {}
                    }
                }
            }
        }

        impl Dispatch<wl_seat::WlSeat, ()> for VpClient {
            fn event(
                _: &mut Self,
                _: &wl_seat::WlSeat,
                _: wl_seat::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for VpClient {
            fn event(
                _: &mut Self,
                _: &ZwlrVirtualPointerManagerV1,
                _: <ZwlrVirtualPointerManagerV1 as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        impl Dispatch<ZwlrVirtualPointerV1, ()> for VpClient {
            fn event(
                _: &mut Self,
                _: &ZwlrVirtualPointerV1,
                _: <ZwlrVirtualPointerV1 as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        struct Peer {
            connection: Connection,
            queue: EventQueue<VpClient>,
            client: VpClient,
        }

        fn peer(h: &mut Harness, sandbox_creator: Option<ClientId>) -> Peer {
            let (server, client) = UnixStream::pair().expect("socket pair");
            let data: Arc<dyn smithay::reexports::wayland_server::backend::ClientData> =
                match sandbox_creator {
                    Some(creator_client_id) => Arc::new(ClientState {
                        security_context: Some(
                            smithay::wayland::security_context::SecurityContext {
                                sandbox_engine: Some("test".to_owned()),
                                app_id: Some("sandboxed".to_owned()),
                                instance_id: None,
                                creator_client_id,
                            },
                        ),
                        ..Default::default()
                    }),
                    None => Arc::new(ClientState::default()),
                };
            h.state
                .display_handle
                .insert_client(server, data)
                .expect("insert wayland client");
            let connection = Connection::from_socket(client).expect("wayland connection");
            let queue = connection.new_event_queue();
            let qh = queue.handle();
            connection.display().get_registry(&qh, ());
            Peer {
                connection,
                queue,
                client: VpClient::default(),
            }
        }

        fn settle(h: &mut Harness, peer: &mut Peer) {
            for _ in 0..16 {
                let _ = peer.connection.flush();
                h.try_pump().expect("compositor pump");
                if let Some(guard) = peer.connection.prepare_read() {
                    match guard.read() {
                        Ok(_) => {}
                        Err(WaylandError::Io(err))
                            if err.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(err) => panic!("client read: {err:?}"),
                    }
                }
                peer.queue
                    .dispatch_pending(&mut peer.client)
                    .expect("client dispatch");
            }
        }

        fn connect_vptr(h: &mut Harness, peer: &mut Peer) -> ZwlrVirtualPointerV1 {
            settle(h, peer);
            let manager = peer
                .client
                .manager
                .as_ref()
                .expect("zwlr_virtual_pointer_manager_v1 global advertised")
                .clone();
            let seat = peer.client.seat.as_ref().expect("wl_seat").clone();
            let qh = peer.queue.handle();
            let vptr = manager.create_virtual_pointer(Some(&seat), &qh, ());
            settle(h, peer);
            vptr
        }

        #[test]
        fn virtual_pointer_manager_is_advertised_at_v2_only_to_native_clients() {
            let mut h = Harness::new("vptr-global");
            // Any client of this display can be named as the context's
            // creator; the tag itself is what `trusted_native` reads.
            let (server, _creator_end) = UnixStream::pair().expect("socket pair");
            let creator = h
                .state
                .display_handle
                .insert_client(server, Arc::new(ClientState::default()))
                .expect("creator client")
                .id();

            let mut native = peer(&mut h, None);
            settle(&mut h, &mut native);
            let advertised = native
                .client
                .globals
                .iter()
                .find(|(interface, _)| interface == "zwlr_virtual_pointer_manager_v1")
                .cloned();
            assert_eq!(
                advertised,
                Some(("zwlr_virtual_pointer_manager_v1".to_owned(), 2)),
                "a native client must see zwlr_virtual_pointer_manager_v1 at Smithay's version 2"
            );
            assert!(native.client.manager.is_some());

            let mut sandboxed = peer(&mut h, Some(creator));
            settle(&mut h, &mut sandboxed);
            assert!(
                !sandboxed.client.globals.is_empty(),
                "the sandboxed client saw no globals at all, so its view proves nothing"
            );
            assert!(
                sandboxed
                    .client
                    .globals
                    .iter()
                    .all(|(interface, _)| interface != "zwlr_virtual_pointer_manager_v1"),
                "a sandboxed client was offered zwlr_virtual_pointer_manager_v1: {:?}",
                sandboxed.client.globals
            );
            assert!(sandboxed.client.manager.is_none());
        }

        #[test]
        fn virtual_pointer_moves_click_and_is_refused_while_locked() {
            let mut h = Harness::new("vptr-drive");
            let (id, ..) = h.create_and_map(400, 300, "vptr-target");
            h.layout(id, 400, 300, false);
            h.pump();
            assert_ne!(
                h.state.focused, id,
                "setup: the target must not start focused"
            );

            let mut peer = peer(&mut h, None);
            let vptr = connect_vptr(&mut h, &mut peer);
            let locate = |h: &Harness| {
                h.state
                    .seat
                    .get_pointer()
                    .expect("pointer")
                    .current_location()
            };

            // A locked session refuses synthetic pointer input outright: the
            // cursor stays where it was, no motion reaches the client, and no
            // click moves the keyboard.
            let before = locate(&h);
            h.state.locked = true;
            vptr.motion_absolute(1, 210, 170, 1920, 1080);
            vptr.button(2, 0x110, wl_pointer::ButtonState::Pressed);
            vptr.button(3, 0x110, wl_pointer::ButtonState::Released);
            vptr.frame();
            settle(&mut h, &mut peer);
            h.pump();
            assert_eq!(
                locate(&h),
                before,
                "a virtual pointer moved the cursor while locked"
            );
            assert!(
                h.client.pointer_pos.is_none(),
                "a locked virtual pointer delivered motion to a client: {:?}",
                h.client.pointer_pos
            );
            assert_ne!(
                h.state.focused, id,
                "a locked virtual pointer clicked a window"
            );

            // Unlocked, the same requests take the ordinary seat path: motion
            // lands on the window's surface-local centre, and a press activates
            // it.
            h.state.locked = false;
            vptr.motion_absolute(4, 210, 170, 1920, 1080);
            vptr.frame();
            settle(&mut h, &mut peer);
            h.pump();
            let at = locate(&h);
            assert!(
                (at.x - 210.0).abs() < 0.5 && (at.y - 170.0).abs() < 0.5,
                "virtual pointer absolute motion landed at {at:?}"
            );
            assert_eq!(h.client.pointer_pos, Some((200.0, 150.0)));

            vptr.button(5, 0x110, wl_pointer::ButtonState::Pressed);
            vptr.frame();
            settle(&mut h, &mut peer);
            h.pump();
            assert_eq!(
                h.state.focused, id,
                "a virtual pointer click did not activate the window"
            );
        }
    }

    /// Pointer motion resolves the window stack once for the whole event and
    /// hands that one index to every hit test it runs — the surface under the
    /// old point, the motion's surface under the new point, and the
    /// follow-mouse window test. Each of those used to walk every window and
    /// call the linear `Space` lookups again.
    #[test]
    fn pointer_motion_resolves_the_window_stack_once_per_event() {
        let input = include_str!("input.rs");
        let input = input.split("#[cfg(test)]").next().unwrap_or(input);
        let start = input
            .find("fn on_pointer_motion<")
            .expect("on_pointer_motion");
        let rest = &input[start..];
        let motion = &rest[..rest
            .find("fn on_pointer_motion_absolute<")
            .expect("the end of on_pointer_motion")];
        let stack_at = motion
            .find("let stack = self.hit_stack();")
            .expect("hit_stack");
        let under_at = motion
            .find("self.surface_under_in(from, &stack)")
            .expect("surface_under_in at from");
        let move_at = motion
            .find("self.move_pointer_in(")
            .expect("move_pointer_in with the event stack");
        assert!(
            motion[move_at..].contains("event.delta()")
                && motion[move_at..].contains("confine_to.as_ref()")
                && motion[move_at..].contains("event.time()")
                && motion[move_at..].contains("&stack"),
            "the motion passes the event's stack into move_pointer_in"
        );
        assert!(
            stack_at < under_at && under_at < move_at,
            "one hit_stack, then every query of the event reads it"
        );
        assert!(
            !motion.contains("self.surface_under("),
            "the motion event must not run a duplicate full-stack surface_under"
        );

        let constraints = include_str!("input/constraints.rs");
        let constraints = constraints
            .split("#[cfg(test)]")
            .next()
            .unwrap_or(constraints);
        let start = constraints
            .find("pub(super) fn move_pointer(")
            .expect("move_pointer");
        let rest = &constraints[start..];
        let move_pointer = &rest[..rest
            .find("pub(super) fn move_pointer_in(")
            .expect("move_pointer_in")];
        assert!(
            move_pointer.contains("let stack = self.hit_stack();")
                && move_pointer
                    .contains("self.move_pointer_in(from, delta, confine_to, time, &stack);"),
            "the standalone move_pointer builds the stack once and shares it"
        );
        let start = constraints
            .find("pub(super) fn move_pointer_in(")
            .expect("move_pointer_in");
        let rest = &constraints[start..];
        let body = &rest[..rest
            .find("fn mark_pointer_outputs_dirty(")
            .expect("the end of move_pointer_in")];
        assert!(
            body.contains("self.surface_under_in(pos, stack)"),
            "move_pointer_in must reuse the event stack"
        );
        assert!(
            body.contains("self.window_under_in(pos, stack)"),
            "follow-mouse must reuse the event stack"
        );
        assert!(
            body.contains("stack.bbox_of(&window)"),
            "follow-mouse's shrink test must read the stack's bbox, not Space::element_bbox"
        );
        assert!(
            !body.contains("self.surface_under(")
                && !body.contains("self.window_under(")
                && !body.contains("self.space.element_bbox("),
            "move_pointer_in must not repeat the stack traversal"
        );

        let capture = include_str!("state/capture.rs");
        let capture = capture.split("#[cfg(test)]").next().unwrap_or(capture);
        let start = capture
            .find("pub(crate) fn hit_stack(&self)")
            .expect("hit_stack");
        let rest = &capture[start..];
        let hit_stack = &rest[..rest
            .find("/// Whether a capture is waiting")
            .expect("the end of hit_stack")];
        assert!(
            hit_stack.contains("self.space.elements().rev()")
                && hit_stack.contains("self.space.element_location(window)")
                && hit_stack.contains("self.view_scale_clip(window)")
                && hit_stack.contains("window.bbox_with_popups()"),
            "hit_stack resolves every per-window answer in one pass"
        );
        let start = capture
            .find("fn surface_under_with(")
            .expect("surface_under_with");
        let rest = &capture[start..];
        let under = &rest[..rest
            .find("pub(crate) fn layer_hit_at(")
            .expect("the end of surface_under_with")];
        assert!(
            under.contains("for entry in &stack.windows {"),
            "surface_under_with reads the event's resolved stack"
        );
        assert!(
            !under.contains("self.space.element_location(")
                && !under.contains("self.view_scale_clip("),
            "surface_under_with must not re-scan the Space or views per window"
        );
        let start = capture
            .find("pub(crate) fn window_under_in(")
            .expect("window_under_in");
        let rest = &capture[start..];
        let under = &rest[..rest.find("fn clipped_out_with(").unwrap_or(rest.len())];
        assert!(
            under.contains("for entry in &stack.windows {"),
            "window_under_in reads the event's resolved stack"
        );
        assert!(
            !under.contains("self.space.element_bbox(")
                && !under.contains("self.space.element_location("),
            "window_under_in must not redo the linear Space lookups"
        );
    }
}
