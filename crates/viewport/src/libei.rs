// SPDX-License-Identifier: GPL-3.0-or-later
//
// The EI server, which is how a remote-desktop session drives this machine
// when it is not doing it one D-Bus call at a time.
//
// Version 2 of org.freedesktop.impl.portal.RemoteDesktop added one method,
// ConnectToEIS, and it exists because the eleven Notify calls beside it are a
// round trip through the portal frontend per input event. A remote pointer
// moves hundreds of times a second; a remote session typing at speed sends two
// messages a keystroke. Every one of them is a message the bus thread has to
// receive, check against a grant and forward over a channel. libei replaces
// the whole of that with a socket the application speaks to directly, and the
// events arrive here already batched into frames.
//
// The socket is a `socketpair`. The bus thread makes the pair and hands one
// half to the application as the file descriptor ConnectToEIS answers with —
// see `screencast::remote::connect_to_eis` — and sends the other half here.
// That split is not an arrangement of convenience: neither thread can do the
// other's job. The bus thread cannot build the `eis::Context`, because a
// context is read by a calloop source that owns it, calloop is the
// compositor's loop, and `ViewportState` is not `Send`. The compositor thread
// cannot answer the D-Bus call, because that is a synchronous reply on the
// connection the settings portal shares and it has to carry an fd back
// immediately. So the pair is made where the answer is needed and the reading
// end travels over the channel that already carries every other portal
// message, exactly as `Message::Inject` does.
//
// Consent is enforced when the connection is set up rather than per event,
// which is the opposite of the Notify path and the stronger of the two. There,
// every call names a session and is checked against what that session was
// granted, because a D-Bus method is reachable whether or not it should be.
// Here the grant decides which devices exist at all: a session allowed a mouse
// and not a keyboard is given a seat with no keyboard on it, so there is no
// object for the client to bind and no keystroke it can compose. That is read
// from `granted_devices` and never from `wanted_devices`, which is what the
// application asked for and is not a permission.
//
// Revocation is the other half of that, and it is the half the Notify path
// gets for free: there, closing a session takes the row out of the table and
// the next event is dropped. Here the client is already holding a socket, and
// a socket outlives a table. So a live connection is remembered by session
// handle, and the session ending — the frontend calling Close, or the
// frontend's own bus name going away — drops the calloop source, which drops
// the context, which closes this end of the socket. The client reads
// end-of-file and stops. It is the only teardown that is not a request the
// client could decline.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;

use smithay::backend::input::{
    AbsolutePositionEvent as _, ButtonState, Event as _, InputEvent, InputTime, KeyState,
    KeyboardKeyEvent as _, PointerButtonEvent as _, TouchEvent as _,
};
use smithay::backend::libei::{
    EiInput, EiInputConnection, EiInputEvent, EiInputSeat, EiRegion, SpecialEvent,
};
use smithay::input::keyboard::{Keycode, Keysym, XkbConfig};
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::reis::eis;
use smithay::utils::{Logical, Point, Rectangle};
use zbus::OwnedObjectPath;

use crate::screencast::remote::{DEVICE_KEYBOARD, DEVICE_POINTER, DEVICE_TOUCHSCREEN};
use crate::state::ViewportState;

/// What the seat and its devices are called.
///
/// The client shows these to whoever is driving — a remote-support tool lists
/// the devices it has bound — so they name this compositor rather than the
/// protocol. Fixed strings rather than anything the application supplies: an
/// application that could name its own devices could name them after the
/// user's own hardware.
const SEAT_NAME: &str = "viewport";
const KEYBOARD_NAME: &str = "viewport remote keyboard";
const POINTER_NAME: &str = "viewport remote pointer";
const ABSOLUTE_NAME: &str = "viewport remote pointer (absolute)";
const TOUCH_NAME: &str = "viewport remote touchscreen";
const TEXT_NAME: &str = "viewport remote text";

/// Every libei connection this compositor is serving, by the portal session
/// that is allowed to have it.
///
/// Keyed by session handle rather than kept as a list, because both things
/// ever done to one are done by name: the frontend closes a session, and this
/// is what says which socket that was. One connection per session — a second
/// ConnectToEIS on the same handle replaces the first, for the reason given on
/// [`ViewportState::connect_eis`].
#[derive(Default)]
pub struct Connections {
    live: HashMap<OwnedObjectPath, Connection>,
    /// What every connected client was last told the modifiers are.
    ///
    /// One value for all of them, because there is one seat and they are all
    /// being told about it. Kept so that ordinary typing — which changes the
    /// modifier state twice per shifted character — does not put two messages
    /// on every remote socket per keystroke when nothing a client cares about
    /// has changed. A client that connects later is caught up by
    /// [`ViewportState::prime_eis_modifiers`] rather than by this.
    modifiers: Option<smithay::input::keyboard::SerializedMods>,
}

impl Connections {
    /// Whether this modifier state is news, and remember it if it is.
    ///
    /// Split out from the send so the rule can be tested without a socket:
    /// ordinary typing moves the modifier state twice per shifted character
    /// and almost none of that is a change any client has to hear about.
    fn changed(&mut self, mods: smithay::input::keyboard::SerializedMods) -> bool {
        if self.modifiers == Some(mods) {
            return false;
        }
        self.modifiers = Some(mods);
        true
    }
}

/// The four numbers `ei_keyboard.modifiers` takes, in the order it takes them.
///
/// Written once because the order is a trap: `wl_keyboard.modifiers` is
/// depressed, latched, locked, group, and libei's is depressed, **locked,
/// latched**, group. Both are bitmasks over the same modifiers, so swapping
/// the middle pair compiles, runs, and shows up only as a held Shift that a
/// remote client reads as a latched one.
fn modifier_args(mods: smithay::input::keyboard::SerializedMods) -> (u32, u32, u32, u32) {
    (
        mods.depressed,
        mods.locked,
        mods.latched,
        mods.layout_effective,
    )
}

/// The rectangles a client is told about, in the frame EI can carry.
///
/// EI's `ei_device.region` takes unsigned offsets and sizes, and Smithay
/// clamps a negative origin to zero (`region.rect.loc.x.max(0)` when it
/// writes the event). Handing it the layout as it stands therefore advertises
/// every output left of the origin *on top of* the output at the origin: the
/// two regions overlap exactly, a client correlating by picture picks by
/// enumeration order, and a click in the left-hand picture fills in at the
/// origin of the right-hand screen. The desk's own coordinates can be
/// negative — `output.configure` and wlr-output-management both accept them;
/// the bound is ±`MAX_LAYOUT_COORD` — so this is the normal multi-monitor
/// shape, not an exotic one.
///
/// So the whole layout is shifted by one origin: the smallest corner of the
/// bounding box of every output, negated. Every advertised rectangle then
/// starts at or after zero, two outputs stay side by side in the order they
/// were in, and a point crossing from one into the next reads the same from
/// either end. The shift is the client's incoming coordinates too — see
/// [`eis_point_to_layout`] — which is why the inverse has to be the same
/// number for the regions a client was last given and the ones it is being
/// given now: a layout change re-advertises, and Smithay replaces the
/// absolute devices while it does, so the client re-reads the regions before
/// it points again.
///
/// Sizes are carried unchanged, scales and mapping ids with them: the shift
/// moves a rectangle; it does not resize it. Degenerate rectangles (an
/// output reporting no size) are dropped, and dropped *before* the frame is
/// taken, so a sizeless output at the far left does not push every other
/// screen across the desk — it is not a screen a client can point at, and
/// the frame is a function of the screens there are. Outputs
/// are taken as a slice rather than read off the space so the rule can be
/// tested without one — see the tests at the bottom of this file.
fn eis_regions_of(outputs: Vec<(Rectangle<i32, Logical>, f32, Option<String>)>) -> Vec<EiRegion> {
    let live: Vec<_> = outputs
        .into_iter()
        .filter(|(rect, _, _)| rect.size.w > 0 && rect.size.h > 0)
        .collect();
    regions_for(
        &live,
        layout_origin(&live.iter().map(|(rect, _, _)| *rect).collect::<Vec<_>>()),
    )
}

/// The smallest corner of a set of rectangles, in `i64` because the far edge
/// of a rectangle at `i32::MAX` is itself out of range in `i32`.
///
/// `Smithay`'s `Rectangle::merge` adds location to size in `i32`, so a layout
/// whose outputs sit at the extremes wraps the box around to the other end
/// of the range — the same overflow `output_management` bounds accepted
/// layouts against. Folding the corners here, in `i64`, keeps the origin
/// right at any size and lets [`regions_for`] drop what an `i32` cannot carry
/// instead of advertising it at the wrong end. An empty set has no corner:
/// the origin, so there is nothing to shift by.
fn layout_origin(rects: &[Rectangle<i32, Logical>]) -> Point<i64, Logical> {
    rects
        .iter()
        .fold(None::<Point<i64, Logical>>, |best, rect| {
            let corner = Point::new(i64::from(rect.loc.x), i64::from(rect.loc.y));
            Some(best.map_or(corner, |best| {
                Point::new(best.x.min(corner.x), best.y.min(corner.y))
            }))
        })
        .unwrap_or_default()
}

/// [`EiRegion`]s for `outputs`, shifted by `origin` into EI's unsigned frame.
///
/// Split from [`eis_regions_of`] so the frame and the shift can be pinned
/// separately: the frame is whatever [`layout_origin`] finds, and this is
/// what that number does to a rectangle. A rectangle whose shifted origin or
/// far edge does not fit in `i32` is dropped rather than clamped — clamping
/// would put it on a screen it is not on, which is worse than not advertising
/// it, and an output the compositor accepted is inside
/// `MAX_LAYOUT_COORD`, so the drop is reachable only for a rectangle that
/// arrived some other way. A rectangle with no area is dropped for the
/// reason given on [`eis_regions_of`].
fn regions_for(
    outputs: &[(Rectangle<i32, Logical>, f32, Option<String>)],
    origin: Point<i64, Logical>,
) -> Vec<EiRegion> {
    outputs
        .iter()
        .filter_map(|(rect, scale, mapping_id)| {
            if rect.size.w <= 0 || rect.size.h <= 0 {
                return None;
            }
            let x = i64::from(rect.loc.x).checked_sub(origin.x)?;
            let y = i64::from(rect.loc.y).checked_sub(origin.y)?;
            let far_x = x.checked_add(i64::from(rect.size.w))?;
            let far_y = y.checked_add(i64::from(rect.size.h))?;
            if x < 0 || y < 0 || far_x > i64::from(i32::MAX) || far_y > i64::from(i32::MAX) {
                return None;
            }
            Some(EiRegion {
                rect: Rectangle::new(Point::new(x as i32, y as i32), rect.size),
                scale: *scale,
                mapping_id: mapping_id.clone(),
            })
        })
        .collect()
}

/// A position a libei client sent, in the layout's coordinates.
///
/// The client answers in the frame it was advertised — the shifted one — so
/// the shift that put it there comes back off here: advertised =
/// layout − origin, hence layout = advertised + origin. Subtracting an
/// origin the layout has since moved away from is the wrong place to land,
/// but landing somewhere wrong is what the pair of regions already
/// advertised either way; the refresh that replaces the devices is what
/// brings the client back in step, and it runs on every layout change.
///
/// The addition is in `f64`, the type the pointer path works in, so a
/// client sending the far corners of an `i32`-sized region does not wrap:
/// `u32::MAX` in an `f32` event is not a place on any desk this compositor
/// will place, and arriving there as a large finite number the hit test
/// rejects is the whole of the duty. Smithay's absolute events are `f32`, so
/// nothing here can be handed a non-finite value the protocol did not carry.
fn eis_point_to_layout(
    point: Point<f64, Logical>,
    origin: Point<i64, Logical>,
) -> Point<f64, Logical> {
    Point::new(point.x + origin.x as f64, point.y + origin.y as f64)
}

/// One libei client.
struct Connection {
    /// What the calloop source is called, so it can be dropped again. Dropping
    /// it is the revocation; see the note at the top of this file.
    token: RegistrationToken,
    /// What the person at the machine allowed this session, as the portal's
    /// bitmask.
    ///
    /// Kept on the connection rather than looked up when the client finishes
    /// its handshake: the session's row lives on the bus thread's side of the
    /// channel behind a lock, and reading it from here would be this thread
    /// asking that one a question it has already answered. The answer cannot
    /// go stale either — a grant is only ever revoked by closing the session,
    /// and closing the session takes this whole connection with it.
    devices: u32,
    /// The seat, once the client has finished its handshake and been given
    /// one. Kept so its regions can be refreshed when the monitors move: an
    /// absolute pointer is told the layout's own coordinates, and a layout
    /// that changed without the client hearing about it is a remote pointer
    /// landing on the wrong monitor.
    seat: Option<EiInputSeat>,
    /// The origin the regions on `seat` were shifted by, and what came with
    /// them.
    ///
    /// Absolute events are answered in the frame the client was last
    /// advertised — see [`regions_for`] — so the number that frame was
    /// shifted by has to be remembered to take it back off. The regions ride
    /// along because a refresh is only a refresh when they changed: the
    /// frame is a function of the layout, and a layout notification that
    /// moved nothing (a layer surface reserving its zone) must not replace
    /// the devices under a client mid-gesture. `None` until a seat has been
    /// given, and after it, always the frame the seat is showing.
    advertised: Option<(Point<i64, Logical>, Vec<EiRegion>)>,
    /// What this client is holding down right now.
    held: Held,
}

/// What a client has pressed and not yet let go of.
///
/// Tracked because a libei client is a process at the other end of a socket,
/// and processes are killed mid-drag. Nothing about the seat notices on its
/// own: a button pressed and never released is a button the focused client
/// believes is still down, which is a window that goes on being dragged by a
/// pointer nobody is moving. A modifier is worse — Shift left latched turns
/// every keystroke after it into the wrong character, and nothing corrects it
/// until the person at the machine happens to press and release that key
/// themselves.
#[derive(Default)]
struct Held {
    /// Keys from the ordinary keyboard device, as xkb keycodes. Let go of
    /// through `release_injected_key`, which undoes the bookkeeping their
    /// presses did on the way through `process_input_event`.
    keys: Vec<Keycode>,
    /// Keys pressed through the text device instead, as evdev codes. A list of
    /// its own because they were pressed by a different path — see
    /// [`ViewportState::eis_text_keysym`] — and a release has to travel the
    /// path its press did or it is not the same key going up.
    text_keys: Vec<u32>,
    /// Pointer buttons, by evdev code.
    buttons: Vec<u32>,
    /// How many fingers are down. A count rather than the slots, because there
    /// is only one thing to do about them and it is done to all of them at
    /// once: `wl_touch.cancel` ends the whole sequence, which is exactly what
    /// a touchscreen that has been unplugged mid-gesture means.
    touches: usize,
}

impl Held {
    /// Remember a press, or forget the release that answers it.
    ///
    /// One function for the three lists because the mistake to avoid is the
    /// same in each and is easy to make twice: a press remembered twice is a
    /// key released twice on disconnect, and a release that removes nothing
    /// leaves a key remembered after it is already up — which is the same key
    /// released again later, to a client that has long since moved on.
    fn note<T: PartialEq>(list: &mut Vec<T>, what: T, pressed: bool) {
        match list.iter().position(|held| *held == what) {
            Some(at) if !pressed => {
                list.remove(at);
            }
            None if pressed => list.push(what),
            // A press of something already held, or a release of something
            // that was not: the client is repeating itself or answering an
            // event this end never saw. Neither changes what is down.
            _ => {}
        }
    }
}

impl ViewportState {
    /// Hand a libei client the seat its session was granted.
    ///
    /// Everything here runs on the compositor thread: the context is built
    /// here, the source is inserted here, and the events it produces are
    /// routed here. The bus thread's part was making the socket and deciding
    /// that this session is allowed one.
    ///
    /// A second call for a session that already has a connection replaces it.
    /// Refusing the second instead would leave an application whose client
    /// library dropped its context — which is an ordinary thing for one to do
    /// — with a session that can never be driven again, and there is nothing
    /// to protect by keeping the first: it is the same grant, and its peer has
    /// stopped reading or the application would not be asking for another.
    pub fn connect_eis(&mut self, session: OwnedObjectPath, stream: UnixStream, devices: u32) {
        // Before the new one is built, so that at no point are two sockets for
        // one session both able to type.
        self.revoke_eis(&session);

        let context = match eis::Context::new(stream) {
            Ok(context) => context,
            // Nothing to tell the application: ConnectToEIS answered before
            // this ran, so what it has is an fd whose peer is about to be
            // dropped, which it reads as the server closing the connection.
            Err(e) => {
                tracing::warn!("remote desktop: could not start an EI context: {e}");
                return;
            }
        };

        // The session the events belong to, carried into the callback so that
        // every event can find the grant and the held state that go with it.
        // By value rather than by reference for the obvious reason — the
        // closure outlives this call — and cheap: it is a D-Bus path.
        let path = session.clone();
        let token = match self.loop_handle.insert_source(
            EiInput::new(context),
            move |event, connection, state| {
                state.eis_event(&path, event, connection);
            },
        ) {
            Ok(token) => token,
            Err(e) => {
                tracing::warn!("remote desktop: could not listen on an EI socket: {e}");
                return;
            }
        };

        tracing::info!(
            "remote desktop: {session} is connected over EI and may drive the {}",
            crate::screencast::remote::device_names(devices).join(", ")
        );
        self.eis.live.insert(
            session,
            Connection {
                token,
                devices,
                seat: None,
                advertised: None,
                held: Held::default(),
            },
        );
    }

    /// Take a live libei connection away from a session that is over.
    ///
    /// Called when the frontend closes the session, when the frontend itself
    /// goes away — the two ways a grant ends — and from
    /// [`ViewportState::connect_eis`] when a session asks for a second socket.
    /// Silent when there is nothing to revoke, which is the ordinary case: the
    /// great majority of remote-desktop sessions never call ConnectToEIS at
    /// all, and every one of them is closed.
    pub fn revoke_eis(&mut self, session: &OwnedObjectPath) {
        let Some(connection) = self.eis.live.remove(session) else {
            return;
        };
        tracing::info!("remote desktop: taking the EI socket away from {session}");
        // The source owns the context, which owns the socket, so removing it
        // is what the client actually notices. Done before the held keys are
        // let go of, so that nothing the client sent in the meantime can be
        // read out of the socket and press something after it was released.
        self.loop_handle.remove(connection.token);
        self.release_held(connection.held);
    }

    /// One event from a libei client.
    ///
    /// The dispatcher. `session` is which client it came from, and it is
    /// needed for every event rather than only for the connection ones because
    /// what a client is holding down is per client.
    fn eis_event(
        &mut self,
        session: &OwnedObjectPath,
        event: EiInputEvent,
        connection: &mut EiInputConnection,
    ) {
        match event {
            EiInputEvent::Connected => self.eis_connected(session, connection),
            EiInputEvent::Event(event) => self.eis_input(session, event),
            // The source takes itself out of the loop when it produces this,
            // so the token must not be removed again — a token is an index
            // into calloop's own table and one that has been freed may name
            // somebody else's source by the time it is used. Taking the row
            // out here is also what stops `revoke_eis` from doing exactly
            // that when the session is closed a moment later, which is the
            // usual order: a client disconnects and its application then tidies
            // up its portal session.
            EiInputEvent::Disconnected => {
                tracing::info!("remote desktop: the EI client for {session} disconnected");
                if let Some(connection) = self.eis.live.remove(session) {
                    self.release_held(connection.held);
                }
            }
        }
    }

    /// The client has finished its handshake, so it can be given devices.
    ///
    /// This is where consent is spent. Only the granted devices are added, so
    /// the client's own `ei_seat.bind` cannot reach anything else: the
    /// capabilities are all advertised on the seat, because libei has no way
    /// to advertise fewer, but binding one this end did not create produces no
    /// device and therefore no events. A client that asks for a keyboard on a
    /// pointer-only grant is not refused so much as handed nothing to type
    /// with.
    fn eis_connected(&mut self, session: &OwnedObjectPath, connection: &mut EiInputConnection) {
        let Some(devices) = self.eis.live.get(session).map(|live| live.devices) else {
            // The session was closed between the socket being handed out and
            // the handshake finishing. The source is already gone with it, so
            // there is nothing to add devices to.
            return;
        };
        let regions = self.eis_regions();
        let seat = connection.add_seat(SEAT_NAME);

        if devices & DEVICE_KEYBOARD != 0 {
            // The keymap the seat is actually using, not a default one. A
            // client is sent this keymap and composes keycodes against it, so
            // a Dvorak desk handed a US keymap types transposed letters and
            // nothing anywhere says why.
            let configured = self.keyboard_config.clone();
            let xkb = XkbConfig {
                layout: configured.layout.as_deref().unwrap_or(""),
                variant: configured.variant.as_deref().unwrap_or(""),
                options: configured.options.clone(),
                ..Default::default()
            };
            match seat.add_keyboard(KEYBOARD_NAME, xkb) {
                Ok(()) => {}
                // The same refusal `apply_config` handles when the layout was
                // set: the compositor keeps working and the client gets no
                // keyboard, which is better than a keyboard whose keymap does
                // not match the one the desk is typing on.
                Err(e) => tracing::warn!("remote desktop: no EI keyboard for {session}: {e}"),
            }
            // Typing by keysym or by string, which is the same permission: a
            // text device presses keys, and the grant that allows one allows
            // the other. It is worth having because a keycode can only produce
            // what the keymap has — an application sending a character the
            // desk's layout cannot type has no other way to send it.
            seat.add_text(TEXT_NAME);
        }

        if devices & DEVICE_POINTER != 0 {
            seat.add_pointer(POINTER_NAME);
            // Both kinds, because they answer different questions and an
            // application uses whichever its own end has: a remote-control
            // tool sends the position the operator clicked in the picture it
            // is showing, and something driving a game sends the movement.
            seat.add_pointer_absolute(ABSOLUTE_NAME, &regions);
        }

        if devices & DEVICE_TOUCHSCREEN != 0 {
            seat.add_touch(TOUCH_NAME, &regions);
        }

        let frame = self.eis_frame();
        if let Some(live) = self.eis.live.get_mut(session) {
            live.seat = Some(seat);
            live.advertised = Some(frame);
        }
    }

    /// An input event from a libei client, on its way to the seat.
    ///
    /// Most of it is handed straight to `process_input_event`, which is the
    /// point of using smithay's wrapper at all: `EiInput` is an `InputBackend`
    /// like libinput is, so a remote keystroke is filtered by the same shortcut
    /// table a real one is, wakes the screens the same way, and counts as the
    /// same activity against the idle timer. The Notify path cannot do that —
    /// its events are not `InputEvent`s and never were — which is why it has
    /// its own `inject_*` helpers and why those stay where they are.
    ///
    /// Two kinds of event are not handed over unchanged, and both are about
    /// coordinates. `process_input_event` reads an absolute position as a
    /// fraction of one output, because that is what a touchscreen and a tablet
    /// report; a libei client answers in the coordinates of the regions it was
    /// advertised, because that is what `ei_device.region` told it to use, and
    /// those regions are shifted by one origin — see [`regions_for`] — so the
    /// shift comes back off here before the position is used. Scaling those
    /// against an output would put a remote pointer somewhere the operator
    /// did not click. Both kinds then go through the magnifier's reading of a
    /// place on the glass, because a remote operator is looking at the picture
    /// and clicks what it shows — see [`ViewportState::eis_point_to_content`]
    /// — and on to the same code the other arm ends in: see
    /// [`ViewportState::pointer_absolute_to`] and
    /// [`ViewportState::touch_down_at`].
    fn eis_input(&mut self, session: &OwnedObjectPath, event: InputEvent<EiInput>) {
        if self.locked {
            // Nothing is forwarded, but a release is still news about
            // `held`: a key or button pressed before the lock was let go
            // of while locked (the lock itself already released the seat's
            // keys and cleared the grabs) would otherwise stay in this
            // client's held list and be released a second time, to
            // whoever has focus then, when the client disconnects. Presses
            // under the lock are dropped unrecorded, as they were never
            // forwarded and there is nothing to release for them.
            self.eis_locked_release(session, &event);
            return;
        }
        // The arms below that resolve their own coordinates bypass
        // `process_input_event`, which is where the idle deadlines and the
        // cursor's hide deadline are counted. Count them here, on the
        // original event, exactly as that wrapper would before dispatch:
        // an absolute pointer is pointer use (`uses_the_pointer`), so it
        // resets the hide deadline; a finger down hides the cursor when
        // the config asks (`cursor.hide_on_touch`, in `on_touch_down`);
        // and all three count against the blank and lock deadlines,
        // which a remote operator moving a pointer or touching the glass
        // is using the desk to defeat just as surely as a hand in the
        // room is. The arms that go through `process_input_event` keep
        // counting there, so nothing is counted twice.
        match &event {
            InputEvent::PointerMotionAbsolute { .. } => {
                self.note_input_activity(&event);
                self.cursor_activity();
            }
            InputEvent::TouchDown { .. } => {
                self.note_input_activity(&event);
                if self.cursor_hide.touch() {
                    self.needs_render = true;
                }
            }
            InputEvent::TouchMotion { .. } => {
                self.note_input_activity(&event);
            }
            _ => {}
        }
        match event {
            // Text injected through the client's `ei_text` device — keymap-
            // independent keysyms and UTF-8 text, which Smithay delivers as a
            // special input event rather than as its own `EiInputEvent` arm.
            InputEvent::Special(SpecialEvent::TextKeysym(text)) => self.eis_text_keysym(
                session,
                text.keysym,
                text.state == eis::keyboard::KeyState::Press,
            ),
            InputEvent::Special(SpecialEvent::TextUtf8(text)) => self.eis_text(&text.text),
            InputEvent::Keyboard { event } => {
                let code = event.key_code();
                let pressed = event.state() == KeyState::Pressed;
                if let Some(held) = self.held_by(session) {
                    Held::note(&mut held.keys, code, pressed);
                }
                self.process_input_event::<EiInput>(InputEvent::Keyboard { event });
            }
            InputEvent::PointerButton { event } => {
                let button = event.button_code();
                let pressed = event.state() == smithay::backend::input::ButtonState::Pressed;
                if let Some(held) = self.held_by(session) {
                    Held::note(&mut held.buttons, button, pressed);
                }
                self.process_input_event::<EiInput>(InputEvent::PointerButton { event });
            }
            InputEvent::PointerMotionAbsolute { event } => {
                let at = self
                    .eis_point_to_content((event.x(), event.y()).into(), self.eis_origin(session));
                self.pointer_absolute_to(at, event.time());
            }
            InputEvent::TouchDown { event } => {
                let at = self
                    .eis_point_to_content((event.x(), event.y()).into(), self.eis_origin(session));
                if let Some(held) = self.held_by(session) {
                    held.touches += 1;
                }
                self.touch_down_at(event.slot(), at, event.time());
            }
            InputEvent::TouchMotion { event } => {
                let at = self
                    .eis_point_to_content((event.x(), event.y()).into(), self.eis_origin(session));
                self.touch_motion_at(event.slot(), at, event.time());
            }
            InputEvent::TouchUp { event } => {
                if let Some(held) = self.held_by(session) {
                    held.touches = held.touches.saturating_sub(1);
                }
                self.process_input_event::<EiInput>(InputEvent::TouchUp { event });
            }
            InputEvent::TouchCancel { event } => {
                if let Some(held) = self.held_by(session) {
                    held.touches = 0;
                }
                self.process_input_event::<EiInput>(InputEvent::TouchCancel { event });
            }
            // A device the client has just bound. Handed on like the rest —
            // it means nothing different coming from a socket — and then used
            // for the one thing only this moment can do: a keyboard that has
            // this instant appeared is a keyboard that can now be told what
            // the modifiers are. Before it, there was nothing to tell.
            InputEvent::DeviceAdded { device } => {
                self.process_input_event::<EiInput>(InputEvent::DeviceAdded { device });
                self.prime_eis_modifiers(session);
            }
            // Relative motion, scrolling, the frame that ends a set of touches,
            // and the devices going away as the client unbinds them. None of
            // them can leave anything held and none of them mean anything
            // different coming from a socket.
            event => self.process_input_event::<EiInput>(event),
        }
    }

    /// Forget whatever a release that arrived under the lock let go of.
    ///
    /// Only releases are news: a press under the lock was never forwarded,
    /// so it was never recorded and there is nothing to forget for it. A
    /// release answers a press from before the lock, which was forwarded
    /// and recorded — and which the lock's own key and grab sweep has
    /// already let go of on the seat — so forgetting it here is what stops
    /// disconnect cleanup from releasing it a second time. Text-device
    /// keys are forgotten by the code their press used, looked up the same
    /// way [`ViewportState::eis_text_keysym`] looks it up.
    fn eis_locked_release(&mut self, session: &OwnedObjectPath, event: &InputEvent<EiInput>) {
        match event {
            InputEvent::Keyboard { event } if event.state() == KeyState::Released => {
                if let Some(held) = self.held_by(session) {
                    Held::note(&mut held.keys, event.key_code(), false);
                }
            }
            InputEvent::PointerButton { event } if event.state() == ButtonState::Released => {
                if let Some(held) = self.held_by(session) {
                    Held::note(&mut held.buttons, event.button_code(), false);
                }
            }
            InputEvent::TouchUp { .. } => {
                if let Some(held) = self.held_by(session) {
                    held.touches = held.touches.saturating_sub(1);
                }
            }
            InputEvent::TouchCancel { .. } => {
                if let Some(held) = self.held_by(session) {
                    held.touches = 0;
                }
            }
            InputEvent::Special(SpecialEvent::TextKeysym(text))
                if text.state != eis::keyboard::KeyState::Press =>
            {
                let Some(keyboard) = self.seat.get_keyboard() else {
                    return;
                };
                let keysym = Keysym::new(text.keysym);
                if let Some(code) = keyboard.keycode_for_keysym(keysym) {
                    let code = code.raw().saturating_sub(8);
                    if let Some(held) = self.held_by(session) {
                        Held::note(&mut held.text_keys, code, false);
                    }
                }
            }
            _ => {}
        }
    }

    /// A key pressed by keysym rather than by keycode, through the text device.
    ///
    /// `inject_keysym` is the compositor's existing answer to "type this
    /// symbol" and this is deliberately the same journey — the keysym is
    /// looked up in the seat's keymap and the key that produces it is pressed —
    /// but done a step at a time here, because the code that was pressed is
    /// what has to be released if the client disappears while holding it, and
    /// `inject_keysym` does not say which one it used.
    fn eis_text_keysym(&mut self, session: &OwnedObjectPath, keysym: u32, pressed: bool) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let keysym = Keysym::new(keysym);
        let Some(code) = keyboard.keycode_for_keysym(keysym) else {
            tracing::debug!(
                "remote desktop: no key in this layout produces {}",
                smithay::input::keyboard::xkb::keysym_get_name(keysym)
            );
            return;
        };
        // Back to evdev's numbering, which is what `inject_key` takes: xkb's
        // codes are offset by eight from it.
        let code = code.raw().saturating_sub(8);
        if let Some(held) = self.held_by(session) {
            Held::note(&mut held.text_keys, code, pressed);
        }
        self.inject_key(code, pressed);
    }

    /// A string the client asked to have typed.
    ///
    /// Pressed and released a character at a time, which is what the text
    /// device is for: an application that has a string and no idea what
    /// keyboard is at the other end. Nothing is remembered as held, because
    /// nothing is left down — a character that cannot be typed on this layout
    /// is skipped by `inject_keysym`, with its own line in the log.
    fn eis_text(&mut self, text: &str) {
        for character in text.chars() {
            let keysym = smithay::input::keyboard::xkb::utf32_to_keysym(character as u32);
            self.inject_keysym(keysym.raw(), true);
            self.inject_keysym(keysym.raw(), false);
        }
    }

    /// What a given client is holding down, if it is still connected.
    fn held_by(&mut self, session: &OwnedObjectPath) -> Option<&mut Held> {
        self.eis.live.get_mut(session).map(|live| &mut live.held)
    }

    /// Let go of everything a client that has gone was holding.
    ///
    /// In the order a person would: keys first, because a latched modifier
    /// changes what everything else means, then the buttons, then the fingers.
    ///
    /// Buttons go through `on_pointer_button_at`, the handler their presses
    /// travelled, and not through `inject_button`: a bare `pointer.button`
    /// release strands the records a press opened — a Mod4 drag is never
    /// ended and the shell never hears `layout.drag.end`, a grab on the
    /// shell is never given its release nor forgotten, a `click+`/`drag+`
    /// decision and a binding suppression outlive the client — and forwards
    /// a release for the presses a drag or a binding swallowed, to a client
    /// that never saw them go down. The handler answers each of those as a
    /// real release would, ending or discarding what the press opened and
    /// forwarding only what was ever forwarded.
    fn release_held(&mut self, held: Held) {
        for code in held.keys {
            self.release_injected_key(code);
        }
        for code in held.text_keys {
            self.inject_key(code, false);
        }
        for button in held.buttons {
            self.on_pointer_button_at(button, ButtonState::Released, InputTime::now());
        }
        // Cancelled rather than lifted: a finger whose device has gone did not
        // finish its gesture, and a client told it was lifted would act on the
        // tap or the swipe that the operator never completed.
        if held.touches > 0 {
            self.inject_touch_cancel();
        }
    }

    /// The coordinate spaces a libei client may point within.
    ///
    /// One per monitor, in the layout's own coordinates, which is what makes a
    /// multi-monitor desk reachable at all: a client sends a position inside
    /// one of these and this end already knows where that is. The scale is the
    /// monitor's, so a client that is looking at a 200% screen's real pixels
    /// can convert; the mapping id is the connector name, which is what ties a
    /// region to the screencast stream showing the same monitor — a
    /// remote-control tool watching DP-1 and clicking in it needs to know which
    /// region that picture is of.
    ///
    /// The rectangles go through [`regions_for`] rather than being handed over
    /// as they stand, for the reason given there: EI regions are unsigned, and
    /// an output left of or above the origin would be advertised over the one
    /// at the origin.
    fn eis_regions(&self) -> Vec<EiRegion> {
        eis_regions_of(
            self.space
                .outputs()
                .filter_map(|output| {
                    Some((
                        self.space.output_geometry(output)?,
                        output.current_scale().fractional_scale() as f32,
                        Some(output.name()),
                    ))
                })
                .collect(),
        )
    }

    /// The frame a client with no seat yet would be given: the origin its
    /// regions are shifted by, and the shifted regions themselves.
    ///
    /// [`ViewportState::eis_regions`] computes the regions half of this on the
    /// way out; this is the reading side of the same pair, so the two cannot
    /// disagree about which number a client is answering in. Recomputed rather
    /// than read off a connection because the computing is the mapping under
    /// test, and it is cheap beside the socket work around it.
    fn eis_frame(&self) -> (Point<i64, Logical>, Vec<EiRegion>) {
        let outputs: Vec<(Rectangle<i32, Logical>, f32, Option<String>)> = self
            .space
            .outputs()
            .filter_map(|output| {
                Some((
                    self.space.output_geometry(output)?,
                    output.current_scale().fractional_scale() as f32,
                    Some(output.name()),
                ))
            })
            .filter(|(rect, _, _)| rect.size.w > 0 && rect.size.h > 0)
            .collect();
        let origin = layout_origin(&outputs.iter().map(|(rect, _, _)| *rect).collect::<Vec<_>>());
        (origin, regions_for(&outputs, origin))
    }

    /// The origin a client's absolute events are answered against.
    ///
    /// The one it was last advertised, not the one the layout has now: a
    /// client points in the frame it was given, and a layout that moved
    /// since is a refresh it has not had yet. `None` for a session with no
    /// seat, whose events there is nothing to route anyway.
    fn eis_origin(&self, session: &OwnedObjectPath) -> Option<Point<i64, Logical>> {
        self.eis
            .live
            .get(session)
            .and_then(|live| live.advertised.as_ref())
            .map(|(origin, _)| *origin)
    }

    /// A position a client sent, as the place in the content it meant.
    ///
    /// Two transforms, in the order a client's numbers travel. `origin` is the
    /// frame the client was last advertised — see [`ViewportState::eis_origin`]
    /// — and the shift that put it there comes back off first, because the
    /// client answers in the frame `ei_device.region` gave it, not in the
    /// layout's own. Everything after that point is in the layout's
    /// coordinates, which is where the second transform starts: the glass is
    /// read as glass, so under the magnifier the spot the operator clicked is
    /// mapped back to the content that spot is showing
    /// ([`ViewportState::glass_to_content`]).
    ///
    /// That second step is not optional for either device here. A touchscreen,
    /// a tablet in absolute mode and a remote pointer or finger are all the
    /// same kind of input — a place on the panel, rather than a movement of
    /// the cursor — and a remote operator clicks what is in the picture they
    /// are watching. Read as content directly, a click on magnified content
    /// lands on the un-magnified interpretation of that spot, which is the
    /// window that used to be there before the zoom.
    ///
    /// A relative mouse is the one input that must not be put through this,
    /// and it never is: it reports a movement, and how far the cursor moves is
    /// unaffected by what the screen is doing with the picture. See the header
    /// of [`crate::magnify`].
    fn eis_point_to_content(
        &self,
        point: Point<f64, Logical>,
        origin: Option<Point<i64, Logical>>,
    ) -> Point<f64, Logical> {
        let at = origin.map_or(point, |origin| eis_point_to_layout(point, origin));
        self.glass_to_content(at)
    }

    /// Tell every connected client what the seat's modifiers are now.
    ///
    /// `ei_keyboard.modifiers` is how a client learns that the compositor's
    /// keyboard state changed under it. It has two sources and a client can
    /// see neither: the person at the machine pressing Shift, and a key the
    /// client itself sent latching Caps Lock. A client composes its keystrokes
    /// against its own idea of the state — press Shift, press a, release both,
    /// for a capital — so a state that drifted is a remote session typing
    /// capitals nobody asked for until something happens to resynchronise it.
    ///
    /// Sent only on a change, because ordinary typing at the desk moves the
    /// modifier state twice per shifted character and a remote client has
    /// nothing to do with most of that. Reading the state is a lock on the
    /// seat's keyboard, so the empty case comes first: a desktop with no
    /// remote session pays nothing for this at all.
    ///
    /// The order the four numbers go in is libei's rather than
    /// `wl_keyboard`'s; see [`modifier_args`].
    pub fn sync_eis_modifiers(&mut self) {
        if self.eis.live.is_empty() {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let mods = keyboard.modifier_state().serialized;
        if !self.eis.changed(mods) {
            return;
        }
        let (depressed, locked, latched, group) = modifier_args(mods);
        for connection in self.eis.live.values() {
            if let Some(seat) = connection.seat.as_ref() {
                seat.keyboard_modifiers(depressed, locked, latched, group);
            }
        }
    }

    /// Tell one client the modifier state it has just become able to hear.
    ///
    /// For the client that has this moment bound a keyboard. Until it does,
    /// `ei_keyboard.modifiers` has no device to go to and saying it is the
    /// same as not saying it — so a session that started while Caps Lock was
    /// on would otherwise be told about it only when somebody pressed Caps
    /// Lock again. The broadcast above cannot serve this: it sends on a
    /// change, and a client arriving into an unchanged state needs the state
    /// rather than the change.
    fn prime_eis_modifiers(&mut self, session: &OwnedObjectPath) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let mods = keyboard.modifier_state().serialized;
        let Some(seat) = self
            .eis
            .live
            .get(session)
            .and_then(|connection| connection.seat.as_ref())
        else {
            return;
        };
        let (depressed, locked, latched, group) = modifier_args(mods);
        seat.keyboard_modifiers(depressed, locked, latched, group);
        // So the next broadcast is measured against what everybody has now
        // been told, rather than re-sending on the first unrelated change.
        self.eis.changed(mods);
    }

    /// Tell every connected client where the monitors are now.
    ///
    /// Called when the layout changes, because a region is fixed when the
    /// device is made: a client told about a screen that has since been
    /// unplugged, moved or rescaled goes on pointing into a coordinate space
    /// that no longer describes the desk. Smithay answers that by replacing the
    /// absolute devices, so the client sees them go and come back — which is
    /// why this is not called on every commit but only where the layout is
    /// settled.
    ///
    /// Gated on the regions having changed, because the layout notification
    /// this now rides on
    /// ([`ViewportState::notify_output_layout`]) also fires for reasons that
    /// moved no output — a layer surface reserving or releasing its zone —
    /// and `update_regions` replaces the absolute devices whether they
    /// changed or not. Re-reading the frame an unchanged layout produces is
    /// what keeps a notification about a bar from ending a remote drag.
    pub fn refresh_eis_regions(&mut self) {
        if self.eis.live.is_empty() {
            return;
        }
        let frame = self.eis_frame();
        for connection in self.eis.live.values_mut() {
            if connection.advertised.as_ref() == Some(&frame) {
                continue;
            }
            if let Some(seat) = connection.seat.as_ref() {
                seat.update_regions(&frame.1);
            }
            connection.advertised = Some(frame.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A press is remembered once and a release forgets it. Both halves
    /// matter: the first is a key released twice on disconnect, the second a
    /// key released to a client that let go of it a minute ago.
    #[test]
    fn what_is_held_is_what_was_pressed() {
        let mut held: Vec<u32> = Vec::new();
        Held::note(&mut held, 0x110, true);
        assert_eq!(held, [0x110]);
        // A repeat is not a second press. A libei client may send one — key
        // repeat is the client's own business — and two entries would be two
        // releases.
        Held::note(&mut held, 0x110, true);
        assert_eq!(held, [0x110]);
        Held::note(&mut held, 0x111, true);
        Held::note(&mut held, 0x110, false);
        assert_eq!(held, [0x111]);
        // And a release of something never pressed leaves nothing behind.
        Held::note(&mut held, 0x112, false);
        assert_eq!(held, [0x111]);
    }

    fn mods(depressed: u32, latched: u32, locked: u32) -> smithay::input::keyboard::SerializedMods {
        smithay::input::keyboard::SerializedMods {
            depressed,
            latched,
            locked,
            layout_effective: 0,
        }
    }

    /// libei takes locked before latched, and `wl_keyboard` takes them the
    /// other way round. Both are bitmasks over the same modifiers, so getting
    /// it wrong compiles and runs — a held Shift arrives at the client as a
    /// latched one, which is a remote session that keeps shifting long after
    /// the key came up.
    #[test]
    fn the_argument_order_is_libeis_and_not_waylands() {
        let (depressed, locked, latched, group) =
            modifier_args(smithay::input::keyboard::SerializedMods {
                depressed: 1,
                latched: 2,
                locked: 4,
                layout_effective: 8,
            });
        assert_eq!((depressed, locked, latched, group), (1, 4, 2, 8));
    }

    /// Only a change is worth a message. Ordinary typing at the desk moves the
    /// modifier state twice per shifted character, and a remote client has
    /// nothing to do with most of that — without this every keystroke somebody
    /// types puts two more messages on every remote socket.
    #[test]
    fn the_same_state_twice_is_said_once() {
        let mut connections = Connections::default();
        assert!(connections.changed(mods(0, 0, 0)), "nothing was ever sent");
        assert!(!connections.changed(mods(0, 0, 0)));
        assert!(connections.changed(mods(1, 0, 0)), "shift went down");
        assert!(!connections.changed(mods(1, 0, 0)));
        assert!(connections.changed(mods(0, 0, 0)), "and came back up");
    }

    /// A latched modifier and a locked one are not the same state, even where
    /// the same bits are set. Caps Lock latching and Caps Lock locking are the
    /// difference between one capital and every capital after it.
    #[test]
    fn latched_and_locked_are_different_news() {
        let mut connections = Connections::default();
        assert!(connections.changed(mods(0, 2, 0)));
        assert!(connections.changed(mods(0, 0, 2)));
    }

    /// A client that dies holding a button has to have its release end the
    /// gesture its press opened.
    ///
    /// `release_held` used to answer it with `inject_button`, which is a bare
    /// `pointer.button` — so the Mod4 drag the press started stayed in
    /// `pointer_drag` for ever, and the shell was never told
    /// `layout.drag.end`. The window went on being dragged by a dead
    /// process's button. `on_pointer_button_at` is the path the press
    /// travelled, so the release answers it the way a real one does.
    #[test]
    fn a_dead_clients_button_release_ends_the_drag_its_press_opened() {
        let (mut state, _outputs) = screen(&[(0, 0)]);
        state.pointer_drag = Some(crate::state::PointerDrag {
            id: crate::views::NO_VIEW,
            button: 0x110,
            kind: crate::state::DragKind::Pan,
            edges: (false, false),
            edge: None,
            last: Point::new(0.0, 0.0),
            pending: (0.0, 0.0),
            sent: None,
            client_requested: false,
        });
        state.release_held(Held {
            buttons: vec![0x110],
            ..Default::default()
        });
        assert!(
            state.pointer_drag.is_none(),
            "the drag the press opened is over, not left running for a client that is gone"
        );
    }

    /// And the grab record a press on the shell's own page leaves behind is
    /// dropped by the same release: the button came up, and nothing else is
    /// going to say so for a client that has disconnected.
    #[test]
    fn a_dead_clients_button_release_drops_the_shells_grab_record() {
        let (mut state, _outputs) = screen(&[(0, 0)]);
        state.shell_grabbed_buttons.push(crate::input::ShellGrab {
            button: 0x110,
            press: Point::new(0.0, 0.0),
        });
        state.release_held(Held {
            buttons: vec![0x110],
            ..Default::default()
        });
        assert!(
            state.shell_grabbed_buttons.is_empty(),
            "the shell's grab went with the button that held it"
        );
    }

    /// The key-release sweep tells the bar what the seat's modifiers settled
    /// on, exactly as the physical key path does. A Mod4 key let go of by a
    /// device removal — or by the lock — was otherwise still "held" as far as
    /// the bar is concerned, and a `bar: auto` desk drew the bar for a key
    /// nobody was pressing.
    #[test]
    fn a_key_sweep_tells_the_bar_the_logo_key_came_up() {
        let (mut state, _outputs) = screen(&[(0, 0)]);
        // The bar only rides on Mod4 when it is set to appear on it.
        state.config.bar = Some("auto".to_owned());
        let super_l = smithay::input::keyboard::xkb::Keysym::Super_L;
        assert!(
            state.inject_keysym(super_l.raw(), true),
            "the layout has a logo key"
        );
        assert!(state.logo_held, "the press told the bar Mod4 is down");

        state.release_held_keys();

        assert!(!state.logo_held, "the sweep told the bar the key came up");
        // And the seat let go of it, which is what the sweep is for: the
        // keyboard that was holding it is not there to send the release.
        let keyboard = state.seat.get_keyboard().expect("a keyboard");
        assert!(
            keyboard.pressed_keys().is_empty(),
            "nothing is left depressed on a device that is gone"
        );
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new(Point::new(x, y), smithay::utils::Size::from((w, h)))
    }

    /// A compositor with one 1920x1080 monitor per entry of `monitors`, at the
    /// positions given, and the outputs returned so the caller keeps them
    /// alive: dropping the last handle takes the screen off the space.
    fn screen(monitors: &[(i32, i32)]) -> (ViewportState, Vec<smithay::output::Output>) {
        use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
        use smithay::utils::Transform;

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        let outputs = monitors
            .iter()
            .enumerate()
            .map(|(index, (x, y))| {
                let output = Output::new(
                    format!("TEST-{}", index + 1),
                    PhysicalProperties {
                        size: (0, 0).into(),
                        subpixel: Subpixel::Unknown,
                        make: "Viewport".to_owned(),
                        model: "Test".to_owned(),
                        serial_number: String::new(),
                    },
                );
                let mode = Mode {
                    size: (1920, 1080).into(),
                    refresh: 60_000,
                };
                output.change_current_state(
                    Some(mode),
                    Some(Transform::Normal),
                    None,
                    Some((0, 0).into()),
                );
                output.set_preferred(mode);
                state.map_output_at(&output, (*x, *y));
                output
            })
            .collect();
        (state, outputs)
    }

    /// Point the compositor's cursor at a place in the layout.
    fn put_pointer(state: &ViewportState, at: Point<f64, Logical>) {
        state
            .seat
            .get_pointer()
            .expect("a pointer")
            .set_location(at);
    }

    /// Turn the magnifier on at twice the size.
    fn magnify(state: &mut ViewportState) {
        use crate::magnify::Step;
        state.magnifier.apply(Step::In);
        state.magnifier.apply(Step::In);
        assert_eq!(
            state.magnifier.zoom(),
            2.0,
            "two presses of the default step"
        );
    }

    /// A remote pointer and a remote finger name a place on the glass, so
    /// under the magnifier they land on the content that spot is showing —
    /// the same reading a touchscreen and a tablet get in `touch_position`.
    ///
    /// Read as content outright, which is what this path did, an operator
    /// clicking the middle of the magnified picture lands on whatever the
    /// layout has at the spot they clicked rather than on what the picture
    /// put there: at 2x that is a window 130 logical pixels to the left and
    /// 70 above the one they were looking at.
    #[test]
    fn a_remote_point_is_read_as_a_place_on_the_glass() {
        let (mut state, _outputs) = screen(&[(0, 0)]);
        put_pointer(&state, Point::new(960.0, 540.0));

        // The output starts at the origin, so its region advertises at the
        // origin and nothing is shifted off. With the magnifier off the point
        // stands exactly as the client sent it.
        let frame = Some(Point::new(0, 0));
        let clicked = Point::new(700.0, 400.0);
        assert_eq!(state.eis_point_to_content(clicked, frame), clicked);

        // At 2x, the glass of this output is showing a 960x540 region from
        // (480, 270): the click at (700, 400) is 220 across and 130 down that
        // picture, which is content (830, 470).
        magnify(&mut state);
        assert_eq!(
            state.eis_point_to_content(clicked, frame),
            Point::new(830.0, 470.0)
        );

        // The place the pointer itself is at is the one thing the magnifier
        // does not move. The cursor is drawn through the transform, not put
        // through it, so the view is centred on it and its own spot reads as
        // itself.
        assert_eq!(
            state.eis_point_to_content(Point::new(960.0, 540.0), frame),
            Point::new(960.0, 540.0)
        );
    }

    /// The frame comes off before the glass is read, in that order: a click in
    /// the left-hand picture of a two-monitor desk is a layout point on the
    /// left monitor, and the magnified region it is read against is that
    /// monitor's own — the one the pointer is on.
    #[test]
    fn a_remote_point_unshifts_before_the_glass_is_read() {
        let (mut state, _outputs) = screen(&[(-1920, 0), (0, 0)]);
        put_pointer(&state, Point::new(-960.0, 540.0));
        magnify(&mut state);

        // The layout starts at -1920, so that is the origin both regions were
        // shifted by: the left monitor advertises at (0, 0) and the right one
        // at (1920, 0). A client click at (400, 400) in the left picture is
        // layout (-1520, 400) — 400 across the left monitor's glass, which at
        // 2x from a region origin of (-1440, 270) is content (-1240, 470).
        assert_eq!(
            state.eis_point_to_content(Point::new(400.0, 400.0), Some(Point::new(-1920, 0))),
            Point::new(-1240.0, 470.0)
        );

        // And the right-hand monitor is not magnified at all, because the
        // pointer is not on it: its picture is the layout, so a click in it
        // is the layout point its own region names.
        assert_eq!(
            state.eis_point_to_content(Point::new(2020.0, 400.0), Some(Point::new(-1920, 0))),
            Point::new(100.0, 400.0)
        );
    }

    fn output(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        name: &str,
    ) -> (Rectangle<i32, Logical>, f32, Option<String>) {
        (rect(x, y, w, h), scale, Some(name.to_string()))
    }

    fn region_of(regions: &[EiRegion], name: &str) -> Option<Rectangle<i32, Logical>> {
        regions
            .iter()
            .find(|r| r.mapping_id.as_deref() == Some(name))
            .map(|r| r.rect)
    }

    fn contains(r: Rectangle<i32, Logical>, x: f64, y: f64) -> bool {
        let x = x as i32;
        let y = y as i32;
        x >= r.loc.x
            && x < r.loc.x.saturating_add(r.size.w)
            && y >= r.loc.y
            && y < r.loc.y.saturating_add(r.size.h)
    }

    /// The regression this file exists to prevent: an output left of the
    /// origin advertised at offset zero, which is where the output at the
    /// origin already sits. Smithay clamps a negative `loc` to zero when it
    /// writes `ei_device.region` (`max(0)`), so the two regions overlap
    /// exactly and a click in the left-hand screencast picture lands at the
    /// origin of the right-hand screen. Shifting the layout by its smallest
    /// corner puts the left output at zero and the right one past it, in the
    /// order they were in.
    #[test]
    fn a_negative_output_is_not_advertised_over_the_one_at_the_origin() {
        let outputs = vec![
            output(0, 0, 1920, 1080, 1.0, "DP-1"),
            output(-1920, 0, 1920, 1080, 1.0, "DP-2"),
        ];
        let regions = eis_regions_of(outputs);
        assert_eq!(regions.len(), 2, "both outputs are advertised");
        assert_eq!(region_of(&regions, "DP-2"), Some(rect(0, 0, 1920, 1080)));
        assert_eq!(
            region_of(&regions, "DP-1"),
            Some(rect(1920, 0, 1920, 1080)),
            "the output at the layout origin is shifted past the negative one"
        );
        // And the sizes and scales survive the shift: the region moves, it
        // does not resize.
        let dp1 = regions
            .iter()
            .find(|r| r.mapping_id.as_deref() == Some("DP-1"))
            .expect("DP-1");
        assert_eq!(dp1.rect.size, smithay::utils::Size::from((1920, 1080)));
        assert_eq!(dp1.scale, 1.0);
    }

    /// A pointer crossing the seam between two outputs reads the same from
    /// either side of it, in the frame the client was given — and the shift
    /// comes back off to the layout's own coordinates on the way in.
    #[test]
    fn a_point_crossing_two_outputs_lands_on_the_same_side_when_it_comes_back() {
        let outputs = vec![
            output(0, 0, 1920, 1080, 1.0, "DP-1"),
            output(-1920, 0, 1920, 1080, 1.0, "DP-2"),
        ];
        let origin = layout_origin(&[rect(0, 0, 1920, 1080), rect(-1920, 0, 1920, 1080)]);
        assert_eq!(origin, Point::new(-1920, 0));
        let regions = eis_regions_of(outputs);
        let dp2 = region_of(&regions, "DP-2").expect("DP-2 region");
        let dp1 = region_of(&regions, "DP-1").expect("DP-1 region");

        // The last column of the left screen and the first of the right one
        // are neighbours in the advertised frame — 1919 and 1920 — with
        // nothing between them.
        assert!(contains(dp2, 1919.0, 0.0));
        assert!(!contains(dp1, 1919.0, 0.0));
        assert!(contains(dp1, 1920.0, 0.0));
        assert!(!contains(dp2, 1920.0, 0.0));

        // And the same points, unshifted, are -1 and 0 in the layout: the
        // seam is where it always was.
        assert_eq!(
            eis_point_to_layout(Point::new(1919.0, 0.0), origin),
            Point::new(-1.0, 0.0)
        );
        assert_eq!(
            eis_point_to_layout(Point::new(1920.0, 0.0), origin),
            Point::new(0.0, 0.0)
        );

        // A point past the far edge of the layout stays past it, rather than
        // wrapping back onto a screen.
        let past = eis_point_to_layout(Point::new(3840.0, 0.0), origin);
        assert_eq!(past, Point::new(1920.0, 0.0));
        assert!(!contains(rect(0, 0, 1920, 1080), past.x, past.y));
        assert!(!contains(rect(-1920, 0, 1920, 1080), past.x, past.y));
    }

    /// Above the origin is the same shape rotated: an output stacked over
    /// the primary advertises at zero, and the primary below it.
    #[test]
    fn an_output_above_the_origin_shifts_the_layout_up() {
        let outputs = vec![
            output(0, 0, 1920, 1080, 1.0, "DP-1"),
            output(0, -1080, 1920, 1080, 1.0, "DP-2"),
        ];
        let regions = eis_regions_of(outputs);
        assert_eq!(region_of(&regions, "DP-2"), Some(rect(0, 0, 1920, 1080)));
        assert_eq!(region_of(&regions, "DP-1"), Some(rect(0, 1080, 1920, 1080)));
    }

    /// No negative output, no shift: a layout already starting at the origin
    /// is advertised as it stands, which is the single-monitor desk and
    /// every desk arranged rightwards from the primary.
    #[test]
    fn a_layout_at_the_origin_is_advertised_as_it_stands() {
        let outputs = vec![
            output(0, 0, 1920, 1080, 2.0, "DP-1"),
            output(1920, 0, 1920, 1080, 1.0, "DP-2"),
        ];
        let regions = eis_regions_of(outputs);
        assert_eq!(region_of(&regions, "DP-1"), Some(rect(0, 0, 1920, 1080)));
        assert_eq!(region_of(&regions, "DP-2"), Some(rect(1920, 0, 1920, 1080)));
        let dp1 = regions
            .iter()
            .find(|r| r.mapping_id.as_deref() == Some("DP-1"))
            .expect("DP-1");
        assert_eq!(dp1.scale, 2.0, "the scale rides along unchanged");
    }

    /// The shift is per axis and the frame is the smallest corner, not the
    /// first output: a layout whose leftmost output is neither the first
    /// mapped nor the primary still anchors at its own corner.
    #[test]
    fn the_frame_is_the_smallest_corner_not_the_first_output() {
        let outputs = vec![
            output(1920, 1080, 1920, 1080, 1.0, "DP-1"),
            output(-960, -540, 1920, 1080, 1.0, "DP-2"),
            output(3840, 0, 1920, 1080, 1.0, "DP-3"),
        ];
        let regions = eis_regions_of(outputs);
        // Corner is (-960, -540): DP-2 lands at the origin, DP-1 past it on
        // both axes, DP-3 past it on x only.
        assert_eq!(region_of(&regions, "DP-2"), Some(rect(0, 0, 1920, 1080)));
        assert_eq!(
            region_of(&regions, "DP-1"),
            Some(rect(2880, 1620, 1920, 1080))
        );
        assert_eq!(
            region_of(&regions, "DP-3"),
            Some(rect(4800, 540, 1920, 1080))
        );
    }

    /// An output going away is one region fewer, and the frame is recomputed
    /// from what is left — which is the whole of why a refresh has to reach
    /// the client rather than only be recorded here. The left output leaving
    /// also moves the origin: the survivor advertises at zero again, and a
    /// point the client sends in the new frame lands where the survivor is.
    #[test]
    fn a_removed_output_leaves_no_region_and_the_frame_recentres() {
        let before = vec![
            output(0, 0, 1920, 1080, 1.0, "DP-1"),
            output(-1920, 0, 1920, 1080, 1.0, "DP-2"),
        ];
        assert_eq!(
            region_of(&eis_regions_of(before.clone()), "DP-2"),
            Some(rect(0, 0, 1920, 1080))
        );

        // DP-2 unplugged: the set is one smaller, and its region is gone.
        let after = vec![output(0, 0, 1920, 1080, 1.0, "DP-1")];
        let regions = eis_regions_of(after.clone());
        assert_eq!(regions.len(), 1);
        assert_eq!(region_of(&regions, "DP-1"), Some(rect(0, 0, 1920, 1080)));
        assert_eq!(
            region_of(&regions, "DP-2"),
            None,
            "the unplugged output advertises nothing"
        );

        // The frame moved with it: a click at the survivor's origin in the
        // new frame (0,0) unshifts to the layout's (0,0), not to the old
        // frame's (-1920, 0) — the place the departed monitor used to be.
        let origin = layout_origin(&[rect(0, 0, 1920, 1080)]);
        assert_eq!(origin, Point::new(0, 0));
        assert_eq!(
            eis_point_to_layout(Point::new(0.0, 0.0), origin),
            Point::new(0.0, 0.0)
        );

        // And the other way round: the primary leaving recentres the layout
        // onto the output that is now leftmost.
        assert_eq!(
            region_of(
                &eis_regions_of(vec![output(-1920, 0, 1920, 1080, 1.0, "DP-2")]),
                "DP-2"
            ),
            Some(rect(0, 0, 1920, 1080))
        );
    }

    /// No outputs, no regions and no origin to shift by: a client given an
    /// empty region list has nothing to point into, and a layout with no
    /// screen in it is not a reason to panic on the way to saying so.
    #[test]
    fn no_outputs_means_no_regions_and_no_shift() {
        assert!(eis_regions_of(Vec::new()).is_empty());
        assert_eq!(layout_origin(&[]), Point::new(0, 0));
        assert_eq!(
            eis_point_to_layout(Point::new(5.0, 7.0), layout_origin(&[])),
            Point::new(5.0, 7.0)
        );
    }

    /// An output reporting no size advertises nothing: an empty region at a
    /// clamped origin is a region a client may still be sent into, and the
    /// one at the origin is still there to click.
    #[test]
    fn a_zero_sized_output_advertises_no_region() {
        let outputs = vec![
            output(0, 0, 1920, 1080, 1.0, "DP-1"),
            output(-1920, 0, 0, 0, 1.0, "DP-2"),
        ];
        let regions = eis_regions_of(outputs);
        assert_eq!(regions.len(), 1);
        assert_eq!(region_of(&regions, "DP-1"), Some(rect(0, 0, 1920, 1080)));
        assert_eq!(region_of(&regions, "DP-2"), None);
    }

    /// The extremes of the range: a pair of outputs at opposite ends of it
    /// cannot both be advertised — the layout between them is wider than an
    /// `i32` — and the one that fits is advertised at the shifted origin
    /// while the other is dropped rather than clamped onto a screen at the
    /// other end of the range. `Rectangle::merge` would wrap the box of the
    /// pair around to the same place, which is why the origin fold is in
    /// `i64`. Neither end is reachable through the configuration paths, which
    /// bound a layout to ±`MAX_LAYOUT_COORD` (about a million pixels); these
    /// pin the arithmetic so a path that forgets the bound cannot turn it
    /// into a wrong screen.
    #[test]
    fn extreme_rectangles_are_dropped_rather_than_wrapped() {
        // A lone output at the top of the range shifts to the origin like
        // any other: being alone, it *is* the frame, and its far edge fits.
        let alone_at_max = vec![output(i32::MAX, 0, 1920, 1080, 1.0, "DP-1")];
        assert_eq!(
            region_of(&eis_regions_of(alone_at_max), "DP-1"),
            Some(rect(0, 0, 1920, 1080))
        );

        // At both ends at once, the layout is 2^32 wide and no frame carries
        // both: the bottom end anchors the frame, its region advertises at
        // zero, and the top end — shifted past the range — is dropped.
        let both_ends = vec![
            output(i32::MIN, 0, 1920, 1080, 1.0, "DP-1"),
            output(i32::MAX, 0, 1920, 1080, 1.0, "DP-2"),
        ];
        let regions = eis_regions_of(both_ends.clone());
        assert_eq!(regions.len(), 1, "only the anchoring output fits the frame");
        assert_eq!(region_of(&regions, "DP-1"), Some(rect(0, 0, 1920, 1080)));
        assert_eq!(region_of(&regions, "DP-2"), None);
        for region in &regions {
            assert!(region.rect.loc.x >= 0 && region.rect.loc.y >= 0);
            assert!(region.rect.loc.x.checked_add(region.rect.size.w).is_some());
            assert!(region.rect.loc.y.checked_add(region.rect.size.h).is_some());
        }
        // The origin is the bottom end, folded in i64 without wrapping —
        // in `i32`, `merge` would have read the box as spanning the range
        // the wrong way round.
        assert_eq!(
            layout_origin(&both_ends.iter().map(|(r, _, _)| *r).collect::<Vec<_>>()),
            Point::new(i64::from(i32::MIN), 0)
        );
    }

    /// The accepted layout bound, at its edges: an output at either end of
    /// `MAX_LAYOUT_COORD` shifts cleanly, its far edge inside the range, and
    /// a two-output layout spanning the whole bound fits an `i32` with room
    /// to spare. This is the largest desk the configuration paths will
    /// accept, recomputed rather than assumed.
    #[test]
    fn the_accepted_layout_bound_round_trips() {
        let bound = crate::output_management::MAX_LAYOUT_COORD;
        let outputs = vec![
            output(-bound, 0, 1920, 1080, 1.0, "DP-1"),
            output(bound - 1920, 0, 1920, 1080, 1.0, "DP-2"),
        ];
        let regions = eis_regions_of(outputs.clone());
        assert_eq!(regions.len(), 2);
        let left = region_of(&regions, "DP-1").expect("DP-1");
        let right = region_of(&regions, "DP-2").expect("DP-2");
        assert_eq!(left, rect(0, 0, 1920, 1080));
        // DP-2 sits at `bound - 1920` in the layout and `2*bound - 1920`
        // in the shifted frame: the two regions are 2*bound - 3840 apart,
        // which is the whole accepted span minus both screens.
        assert_eq!(right, rect(2 * bound - 1920, 0, 1920, 1080));
        let origin = layout_origin(&outputs.iter().map(|(r, _, _)| *r).collect::<Vec<_>>());
        assert_eq!(origin, Point::new(i64::from(-bound), 0));
        // A point at the far edge of the right-hand output unshifts back to
        // its layout position, in f64, without wrapping.
        let far = eis_point_to_layout(
            Point::new(f64::from(right.loc.x + right.size.w - 1), 0.0),
            origin,
        );
        assert_eq!(far, Point::new(f64::from(bound - 1), 0.0));
    }

    /// A client sending the far corners of the advertised space: the events
    /// are `f32`, so the largest values arriving are finite floats near
    /// `u32::MAX`, and unshifting them in `f64` stays finite and off every
    /// screen — the hit test's answer, rather than a wrap onto the first
    /// output. This is the inbound half of the extreme-value pin: no `i32`
    /// arithmetic is performed on a client's coordinates at all.
    #[test]
    fn a_client_at_the_far_corner_does_not_wrap_onto_a_screen() {
        let origin = Point::new(-1920, 0);
        let far_x = f64::from(u32::MAX as f32);
        let at = eis_point_to_layout(Point::new(far_x, 0.0), origin);
        assert!(at.x.is_finite() && at.x > f64::from(i32::MAX));
        let outputs = [rect(0, 0, 1920, 1080), rect(-1920, 0, 1920, 1080)];
        assert!(
            outputs.iter().all(|r| !contains(*r, at.x, at.y)),
            "an out-of-bounds client position is on no output, not wrapped onto one"
        );
        // Non-finite input stays non-finite for the caller's own guard to
        // reject (`pointer_absolute_to` refuses it), rather than becoming a
        // finite place on a screen.
        let nan = eis_point_to_layout(Point::new(f64::NAN, 0.0), origin);
        assert!(nan.x.is_nan());
    }
}
