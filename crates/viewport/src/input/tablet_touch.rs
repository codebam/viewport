// SPDX-License-Identifier: GPL-3.0-or-later
//
// Tablet tool and touchscreen event handlers, absolute coordinate mapping,
// and touch/tip focus routing.

use smithay::backend::input::{ButtonState, InputBackend, InputTime};
use smithay::input::tablet::{TabletDescriptor, TabletSeatTrait as _};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Serial, SERIAL_COUNTER};

use crate::state::ViewportState;
use crate::views::NO_VIEW;

impl ViewportState {
    /// A tablet pen's axis state: position, pressure, tilt.
    pub(super) fn on_tablet_tool_axis<
        E: smithay::backend::input::TabletToolAxisEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        let Some(position) = self.touch_position(&event) else {
            return;
        };
        let time = event.time();

        // The pointer moves too: a tablet is also how the cursor gets
        // around, and a client with no tablet support still sees it.
        // Through `pointer_absolute_to` like every other absolute path,
        // so a pen is subject to the same lock, confinement, clamping
        // and drag tracking as a mouse — a raw `pointer.motion` here
        // handed absolute positions to a client that had locked the
        // pointer, and moved the cursor while the session was locked.
        self.pointer_absolute_to(position, time);

        if !self.locked {
            let under = self.surface_under(position);
            if let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool()) {
                tool.axis(self, axis_frame(&event));
                tool.motion(
                    self,
                    under,
                    &smithay::input::tablet::tool::MotionEvent {
                        location: position,
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );
                tool.frame(self, time);
            }
        }
        self.needs_render = true;
    }

    /// A tablet pen coming within range of the tablet, or leaving it.
    pub(super) fn on_tablet_tool_proximity<
        E: smithay::backend::input::TabletToolProximityEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        if self.locked && matches!(event.state(), smithay::backend::input::ProximityState::In) {
            return;
        }
        let Some(position) = self.touch_position(&event) else {
            return;
        };
        let under = self.surface_under(position);
        let time = event.time();
        let dh = self.display_handle.clone();
        let seat = self.seat.tablet_seat();
        let tablet = seat.get_tablet(&TabletDescriptor::from(&event.device()));
        let tool = seat.get_tool(&event.tool());
        let tool = match tool {
            Some(tool) => tool,
            // First sight of this pen. A tablet reports its tools as
            // they arrive rather than up front, because a pen is not
            // plugged in.
            None => self
                .seat
                .tablet_seat()
                .add_wp_tool(self, &dh, &event.tool()),
        };
        let Some(tablet) = tablet else {
            return;
        };

        match event.state() {
            smithay::backend::input::ProximityState::In => tool.proximity_in(
                self,
                under,
                tablet,
                &smithay::input::tablet::tool::ProximityInEvent {
                    location: position,
                    axis: Some(axis_frame(&event)),
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            ),
            smithay::backend::input::ProximityState::Out => {
                // The pen has been lifted away, so whatever it asked
                // the cursor to look like is no longer the answer:
                // the mouse is the device in use again and has its own
                // idea. Left set, a crosshair would follow a pointer
                // that has moved somewhere else entirely.
                self.tablet_cursor_status = None;
                self.needs_render = true;
                tool.proximity_out(
                    self,
                    &smithay::input::tablet::tool::ProximityOutEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                )
            }
        }
        tool.frame(self, time);
    }

    /// A tablet pen touching the tablet, or lifting off.
    pub(super) fn on_tablet_tool_tip<
        E: smithay::backend::input::TabletToolTipEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool()) else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let time = event.time();
        match event.tip_state() {
            smithay::backend::input::TabletToolTipState::Down => {
                // The tip landing is a click, and nothing is clicked behind a
                // lock screen. A pointer button is aimed again by
                // `surface_under`, which answers with the lock surface and
                // nothing else; a tool's tip goes to the focus the tool last
                // reported, which is a window the lock screen now covers, and
                // nothing here can re-aim it. Dropped rather than handed to
                // the wrong client. A lift still goes through: it ends a tip
                // that landed before the lock, and swallowing it would leave
                // the client believing the pen is still down.
                if !self.locked {
                    self.note_user_action_serial(serial);
                    tool.down(
                        self,
                        &smithay::input::tablet::tool::DownEvent { serial, time },
                    );
                    // The tip landing is the click; the keyboard comes
                    // with it, by the same route a finger's does.
                    let at = self
                        .seat
                        .get_pointer()
                        .map(|pointer| pointer.current_location());
                    if let Some(at) = at {
                        let under = self.surface_under(at);
                        self.focus_touch_target(under.as_ref(), at, serial);
                    }
                }
            }
            smithay::backend::input::TabletToolTipState::Up => {
                if !self.locked {
                    self.note_user_action_serial(serial);
                }
                tool.up(
                    self,
                    &smithay::input::tablet::tool::UpEvent { serial, time },
                );
            }
        }
        tool.frame(self, time);
    }

    /// A button on a tablet pen.
    pub(super) fn on_tablet_tool_button<
        E: smithay::backend::input::TabletToolButtonEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        let Some(tool) = self.seat.tablet_seat().get_tool(&event.tool()) else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let time = event.time();
        // A button on the pen is a click, and it goes to the tool's last
        // reported focus like the tip does — a window a lock screen now
        // covers, with nothing here able to re-aim it. A press is dropped
        // behind a lock; a release still goes through, because swallowing it
        // would leave the client believing a button pressed before the lock
        // is still down.
        if !(self.locked && event.button_state() == ButtonState::Pressed) {
            if !self.locked {
                self.note_user_action_serial(serial);
            }
            tool.button(
                self,
                &smithay::input::tablet::tool::ButtonEvent {
                    serial,
                    button: event.button(),
                    state: event.button_state(),
                    time,
                },
            );
        }
        tool.frame(self, time);
    }

    /// A finger put down on a touchscreen.
    pub(super) fn on_touch_down<E: smithay::backend::input::TouchDownEvent<I>, I: InputBackend>(
        &mut self,
        event: E,
    ) {
        // A finger is the pointer already; the arrow beside it is not
        // being used, so `cursor.hide_on_touch` puts it away. Motion
        // brings it back through `cursor_activity`.
        if self.cursor_hide.touch() {
            self.needs_render = true;
        }
        let Some(position) = self.touch_position(&event) else {
            return;
        };
        self.touch_down_at(event.slot(), position, event.time());
    }

    /// A finger moving on a touchscreen.
    pub(super) fn on_touch_motion<
        E: smithay::backend::input::TouchMotionEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        let Some(position) = self.touch_position(&event) else {
            return;
        };
        self.touch_motion_at(event.slot(), position, event.time());
    }

    /// A finger lifted from a touchscreen.
    pub(super) fn on_touch_up<E: smithay::backend::input::TouchUpEvent<I>, I: InputBackend>(
        &mut self,
        event: E,
    ) {
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.note_user_action_serial(serial);
        touch.up(
            self,
            &smithay::input::touch::UpEvent {
                slot: event.slot(),
                serial,
                time: event.time(),
            },
        );
    }

    /// Where an absolute event landed, in the layout's own coordinates.
    ///
    /// Both absolute devices this compositor serves — a touchscreen and a
    /// tablet's pen — report a fraction of the glass, and the glass here is
    /// the whole layout, not one screen: the event is scaled across the
    /// bounding box of every mapped output (the same union a pointer is
    /// clamped to, see `cursor::clamp`), so the pen reaches the second and
    /// third monitor instead of folding every stroke onto the first. The
    /// scaling itself is [`tablet_to_layout`]; this wraps it with the
    /// geometry to scale against and the magnifier, because a pen is aimed at
    /// what is on the screen. A libei client's pointer and touch are the same
    /// kind of input — a place on the glass, not a movement — and take the
    /// same transform in `crate::libei`; the one thing that must not is a
    /// mouse, which reports how far it moved and whose cursor is at a real
    /// place whatever the screen is doing with the picture. See
    /// `ViewportState::glass_to_content`.
    ///
    /// `pub(crate)`, not `pub(super)`: input capture reads an absolute pointer
    /// on this same glass (`intercept_input_capture`), so the one mapping has
    /// to be reachable from `crate::input_capture` too rather than copied
    /// there.
    pub(crate) fn touch_position<
        E: smithay::backend::input::AbsolutePositionEvent<I>,
        I: InputBackend,
    >(
        &self,
        event: &E,
    ) -> Option<Point<f64, Logical>> {
        // The bounding box of every mapped output, folded with
        // `Rectangle::merge` — `None` only when nothing is mapped, which is
        // also when there is no glass to land on.
        let extent = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .reduce(|box_, next| box_.merge(next))?;
        let at = tablet_to_layout(extent, event.x(), event.y());
        Some(self.glass_to_content(at))
    }

    /// A finger put down at a place in the layout.
    ///
    /// Split from the `TouchDown` arm for the reason
    /// [`ViewportState::pointer_absolute_to`] is split from its own: the two
    /// kinds of touch device this compositor has disagree about what the
    /// numbers mean and about nothing else. A real touchscreen reports a
    /// fraction of the screen it is glued to, which `touch_position` scales;
    /// a libei client is told the layout's coordinates and sends those.
    ///
    /// Focus rides along in both, through `focus_touch_target`: whichever
    /// hand put the finger down, the window under it took the keyboard.
    pub fn touch_down_at(
        &mut self,
        slot: smithay::backend::input::TouchSlot,
        position: Point<f64, Logical>,
        time: InputTime,
    ) {
        if !position.x.is_finite() || !position.y.is_finite() {
            return;
        }
        // The pointer button's floor, for touch: a grab installed after
        // the lock (a touch drag-and-drop) receives the down before the
        // surface under the finger is ever asked. Released first, so the
        // finger lands on the lock screen it was aimed at.
        if self.locked {
            self.release_input_grabs();
        }
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.note_user_action_serial(serial);
        let under = self.surface_under(position);

        // The window under the finger takes the keyboard too. There is
        // no other way to focus something on a touchscreen: there is no
        // pointer to click with and no way to reach a chord.
        self.focus_touch_target(under.as_ref(), position, serial);

        touch.down(
            self,
            under,
            &smithay::input::touch::DownEvent {
                slot,
                location: position,
                serial,
                time,
            },
        );
        self.needs_render = true;
    }

    /// A finger that moved to a place in the layout. See
    /// [`ViewportState::touch_down_at`] for why the coordinates arrive already
    /// resolved.
    pub fn touch_motion_at(
        &mut self,
        slot: smithay::backend::input::TouchSlot,
        position: Point<f64, Logical>,
        time: InputTime,
    ) {
        if !position.x.is_finite() || !position.y.is_finite() {
            return;
        }
        // As on the down: a touch grab still standing behind the lock
        // would be fed this motion instead of the lock surface.
        if self.locked {
            self.release_input_grabs();
        }
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let under = self.surface_under(position);
        touch.motion(
            self,
            under,
            &smithay::input::touch::MotionEvent {
                slot,
                location: position,
                time,
            },
        );
    }

    /// Give the keyboard to whatever window a finger or a pen tip landed on.
    ///
    /// The three ways something touches this compositor — a scripted touch, a
    /// real touchscreen, a tablet tool's tip — all want the same thing to
    /// happen next, because from the window's side there is no difference:
    /// input arrived, and it is the one it went to. One opinion, then, not
    /// three that can drift.
    ///
    /// The opinion is the press path's (`on_pointer_button`), not a second
    /// one. A finger is a click with no cursor, so every rule a click is held
    /// to applies: a layer surface takes the keyboard only when it declared
    /// `OnDemand` or `Exclusive`, and a tap on one that declared `None` — a
    /// wallpaper, a passive decoration — leaves the keyboard where it is;
    /// the same table is [`click_focus_target`]. An X11 override-redirect
    /// window is in the `Space` but is no view: a menu asks for the keys and
    /// takes them, a tooltip asks for nothing and gets nothing
    /// ([`crate::keyboard_focus::X11Keyboard`], through
    /// `KeyboardFocus::for_popup`). With none of those under it, the tap
    /// landed on the shell page, and that is what takes the keyboard.
    ///
    /// Nothing takes the keyboard behind a lock screen, exactly as the click
    /// path's focus block is behind `!self.locked`. The lock surface is
    /// focused when the lock goes up (`focus_lock_shell`) and again when a
    /// shell under one restarts, so a tap while locked has nothing to resolve
    /// — and resolving one is harmful: `surface_under` answers a locked,
    /// shell-owned session with the shell's whole buffer, so every tap would
    /// re-focus the page and tell the desk no view holds the keyboard.
    pub(super) fn focus_touch_target(
        &mut self,
        under: Option<&(WlSurface, Point<f64, Logical>)>,
        at: Point<f64, Logical>,
        serial: Serial,
    ) {
        // Nothing takes the keyboard behind a lock screen, exactly as the click
        // path's focus block is behind `!self.locked`. The lock surface is
        // focused when the lock goes up (`focus_lock_shell`) and again when a
        // shell under one restarts, so a tap while locked has nothing to
        // resolve — and resolving one is harmful: `surface_under` answers a
        // locked, shell-owned session with the shell's whole buffer, so every
        // tap would re-focus the page and tell the desk no view holds the
        // keyboard.
        if self.locked {
            return;
        }
        // A press on one of the shell's own keep-focus overlays — the
        // on-screen keyboard — leaves the keyboard where it is. Its keys are
        // typed into whatever holds the keyboard now (`osk.key` reaches the
        // focused client), so taking the focus for the page would type into
        // the page and cancel the text-input the keyboard is raised for. See
        // `OverlayRect::keep_focus`.
        if crate::pointer::over_overlay(&self.shell_overlays.keep_focus, at) {
            return;
        }
        let Some((surface, _)) = under else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        // The surface a role is announced on. A popup's parent, so an xdg
        // popup focuses the window it belongs to — and a menu hanging off a
        // bar is decided by the bar's own declaration, which is how the click
        // path's `layer_hit_at` reads it too.
        let owner = crate::handlers::compositor::owning_root_surface(surface);

        // A layer surface only takes the keyboard if it asked for it. Left
        // ungated, a tap on a wallpaper client or a passive decoration stole
        // the keyboard from whatever was being typed into.
        if let Some(interactivity) = self.layer_interactivity_of(&owner) {
            use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;

            if !matches!(
                interactivity,
                KeyboardInteractivity::OnDemand | KeyboardInteractivity::Exclusive
            ) {
                return;
            }
            self.activate_view(NO_VIEW);
            keyboard.set_focus(self, Some(owner.into()), serial);
            if self.focused != NO_VIEW {
                self.notify_focus(NO_VIEW);
            }
            // A launcher that takes the keyboard is the desk being used, and
            // a window's pointer capture belongs to the window that had it.
            // Left alone, the capture keeps the cursor hidden and every tap
            // aimed at a window behind the launcher — which is why
            // `focus_layer_if_exclusive` and the click path release it here
            // too.
            self.release_any_capture();
            return;
        }

        // An X11 override-redirect window is in the `Space` but is no view, so
        // the view lookup below cannot name it — and focusing it as a bare
        // Wayland surface skips the X server entirely and gave a tooltip the
        // keyboard it never asked for. `for_popup` is the answer the click
        // path gives: a menu takes the keys, a tooltip gets nothing.
        if let Some(window) = self.override_redirect_window_of(&owner) {
            if let Some(focus) = crate::keyboard_focus::KeyboardFocus::for_popup(&window) {
                keyboard.set_focus(self, Some(focus), serial);
            }
            return;
        }

        // Through the view rather than the surface, as the click path does:
        // an X11 window focused as a bare surface gets `wl_keyboard.enter`
        // and no `SetInputFocus`, so the X server stays at `PointerRoot` and
        // the window is never told it has the keyboard.
        //
        // The view is resolved through the owning root surface, so a popup
        // focuses its parent window. A surface with no view — a layer
        // surface, the lock screen — resolves to `NO_VIEW`: the actual
        // keyboard focus still lands on the surface itself, but the
        // compositor's `focused` must follow it, or Close bindings, rule
        // confinement and xdg activation keep acting on the stale window.
        // `notify_focus` activates the view and tells the shell; called
        // unconditionally so a repeated tap on the already-focused window
        // still re-sends through `activate_view` as the click path can.
        let root = crate::handlers::compositor::root_surface(surface);
        let view = self
            .views
            .find_by_surface(&owner)
            .or_else(|| self.views.find_by_surface(&root));
        let focus = view
            .and_then(|view| crate::keyboard_focus::KeyboardFocus::for_window(&view.window))
            .unwrap_or_else(|| surface.clone().into());
        let id = view.map(|view| view.id).unwrap_or(NO_VIEW);
        if let Some(window) = view.map(|view| view.window.clone()) {
            self.space.raise_element(&window, false);
            self.restack();
        }
        keyboard.set_focus(self, Some(focus), serial);
        self.notify_focus(id);
    }

    /// The declared `KeyboardInteractivity` of the layer surface rooted at
    /// `surface`, or `None` when `surface` is not a layer surface.
    ///
    /// Matched by surface rather than by position: the surface a touch landed
    /// on may be a popup hanging off a bar, and the bar is what declared how
    /// much of the keyboard it wants.
    fn layer_interactivity_of(
        &self,
        surface: &WlSurface,
    ) -> Option<smithay::wayland::shell::wlr_layer::KeyboardInteractivity> {
        self.space.outputs().find_map(|output| {
            smithay::desktop::layer_map_for_output(output)
                .layers()
                .find(|layer| layer.wl_surface() == surface)
                .map(|layer| layer.cached_state().keyboard_interactivity)
        })
    }

    /// The X11 override-redirect window that draws through `surface`, if any.
    ///
    /// Such a window sits in the `Space` but is no view — the shell never laid
    /// it out and no view id names it — so it is not reachable through
    /// `Views`. It is the one kind whose claim to the keyboard is a question
    /// ([`crate::keyboard_focus::X11Keyboard`]), which is why the caller needs
    /// to find it rather than treat it as the shell.
    fn override_redirect_window_of(&self, surface: &WlSurface) -> Option<smithay::desktop::Window> {
        self.space
            .elements()
            .find(|window| {
                window
                    .x11_surface()
                    .filter(|x11| x11.is_override_redirect())
                    .and_then(|x11| x11.wl_surface())
                    .is_some_and(|wl| &wl == surface)
            })
            .cloned()
    }
}

/// Where an absolute device's [0, 1]×[0, 1] lands in a layout box.
///
/// An absolute event reports the pen or finger as a fraction of the glass.
/// The glass is the bounding box of the outputs — `touch_position` builds it
/// from the space — and the fraction is stretched across that whole box, so
/// the pen reaches every screen rather than folding onto whichever one the
/// iterator named first. Whether a tablet's own surface spans the box the way
/// the outputs do is the device's business and libinput's; what a compositor
/// owes the client is a point in the layout.
///
/// Pure so a tablet is not needed to test it: inside the box it maps
/// proportionally, out of it it clamps to the edge — some devices report
/// negative or oversize values off the active area
/// (libinput's "tablet-bounds"), and a pen held past the left edge should sit
/// at the left edge, not wrap. An empty box has no inside, and the origin is
/// the only answer that keeps a caller's following arithmetic whole.
fn tablet_to_layout(extent: Rectangle<i32, Logical>, x: f64, y: f64) -> Point<f64, Logical> {
    let (origin, size) = (extent.loc.to_f64(), extent.size.to_f64());
    if size.w <= 0.0 || size.h <= 0.0 {
        return origin;
    }
    let unit = |v: f64| {
        if v.is_nan() {
            0.0
        } else {
            v.clamp(0.0, 1.0)
        }
    };
    Point::new(origin.x + unit(x) * size.w, origin.y + unit(y) * size.h)
}

/// What a tablet event says about the pen, for the axes that changed.
///
/// Only the ones that changed: the protocol is a delta, and reporting an
/// unchanged pressure every event makes a stroke look like it was pressed
/// evenly when it was not.
fn axis_frame<
    E: smithay::backend::input::TabletToolEvent<I>,
    I: smithay::backend::input::InputBackend,
>(
    event: &E,
) -> smithay::input::tablet::tool::AxisFrame {
    smithay::input::tablet::tool::AxisFrame {
        pressure: event.pressure_has_changed().then(|| event.pressure()),
        distance: event.distance_has_changed().then(|| event.distance()),
        tilt: event.tilt_has_changed().then(|| event.tilt()),
        rotation: event.rotation_has_changed().then(|| event.rotation()),
        slider: event.slider_has_changed().then(|| event.slider_position()),
        wheel: event
            .wheel_has_changed()
            .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two side-by-side 1920-wide outputs: the shape of the multi-monitor
    /// desk the first-output bug lost the right half of.
    fn two_outputs() -> Rectangle<i32, Logical> {
        Rectangle::from_extremities((0, 0), (3840, 1080))
    }

    #[test]
    fn a_pen_reaches_across_the_whole_layout_box() {
        // Dead centre is the centre of the box, not of the first output:
        // 0.5 across two 1920-wide outputs lands at x 1920, on the second
        // screen's first column.
        let at = tablet_to_layout(two_outputs(), 0.5, 0.5);
        assert_eq!(at, Point::new(1920.0, 540.0));

        // The corners are the corners of the box.
        assert_eq!(
            tablet_to_layout(two_outputs(), 0.0, 0.0),
            Point::new(0.0, 0.0)
        );
        assert_eq!(
            tablet_to_layout(two_outputs(), 1.0, 1.0),
            Point::new(3840.0, 1080.0)
        );
    }

    #[test]
    fn an_offset_layout_maps_into_itself() {
        // Outputs that do not start at the origin: a row whose left edge is
        // another monitor's right edge. The fraction stretches the box, so
        // the origin travels with it.
        let extent = Rectangle::from_extremities((-1920, 0), (1920, 2160));
        assert_eq!(
            tablet_to_layout(extent, 0.25, 1.0),
            Point::new(-960.0, 2160.0)
        );
    }

    #[test]
    fn a_pen_off_the_tablet_clamps_to_the_edge() {
        // libinput lets some devices report outside the active area; a
        // negative fraction is the left edge, not a wrap into nowhere.
        assert_eq!(
            tablet_to_layout(two_outputs(), -0.5, 1.5),
            Point::new(0.0, 1080.0)
        );
        // Oversize on the right clamps the same way.
        assert_eq!(
            tablet_to_layout(two_outputs(), 2.0, 0.0),
            Point::new(3840.0, 0.0)
        );
    }

    #[test]
    fn an_empty_extent_collapses_to_its_origin() {
        // No outputs means no inside; the origin is the answer that keeps a
        // caller's following arithmetic whole rather than an infinity.
        let empty = Rectangle::from_extremities((100, 100), (100, 100));
        assert_eq!(tablet_to_layout(empty, 0.5, 0.5), Point::new(100.0, 100.0));

        let nan_point = tablet_to_layout(two_outputs(), f64::NAN, f64::INFINITY);
        assert!(nan_point.x.is_finite() && nan_point.y.is_finite());
        assert_eq!(nan_point, Point::new(0.0, 1080.0));
    }

    /// What a tap does to the keyboard, driven against a real desk.
    ///
    /// The rules are pure decisions, but which surface a tap lands on is not:
    /// the hit test walks the layer maps, the window stack and the shell in
    /// one order, and a test of a copy of that order would only be testing
    /// its own copy.
    mod touch_focus {
        use super::*;
        use crate::handlers::test_client::{make_shm_buffer, Harness};
        use crate::views::NO_VIEW;
        use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer as ClientLayer;
        use wayland_protocols_wlr::layer_shell::v1::client::{
            zwlr_layer_surface_v1,
            zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity},
        };

        /// A 300x40 panel against the top-left corner, with the keyboard
        /// declaration it was handed, answering the compositor's surface.
        fn map_panel(
            h: &mut Harness,
            namespace: &str,
            interactivity: KeyboardInteractivity,
        ) -> WlSurface {
            let qh = h.queue.handle();
            let compositor = h.client.compositor.clone().expect("compositor");
            let layer_shell = h.client.layer_shell.clone().expect("layer shell");
            let shm = h.client.shm.clone().expect("shm");

            let surface = compositor.create_surface(&qh, ());
            let layer = layer_shell.get_layer_surface(
                &surface,
                None,
                ClientLayer::Top,
                namespace.to_owned(),
                &qh,
                (),
            );
            layer.set_anchor(Anchor::Top | Anchor::Left);
            layer.set_size(300, 40);
            layer.set_keyboard_interactivity(interactivity);
            surface.commit();
            h.pump();

            let serial = h
                .client
                .layer_configure_serials
                .pop()
                .expect("initial layer configure");
            let (width, height) = h.client.layer_sizes.pop().expect("configured layer size");
            layer.ack_configure(serial);
            let buffer = make_shm_buffer(
                &shm,
                &qh,
                width.max(1) as i32,
                height.max(1) as i32,
                namespace,
            );
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
            h.pump();

            smithay::desktop::layer_map_for_output(&h._output)
                .layers()
                .find(|layer| layer.namespace() == namespace)
                .expect("mapped layer")
                .wl_surface()
                .clone()
        }

        /// Put a mapped window at `x`, top-aligned.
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
            h.pump();
        }

        /// A window mapped at `x` and holding the keyboard.
        fn focused_window(h: &mut Harness, tag: &str, x: i32) -> u32 {
            let (id, ..) = h.create_and_map(400, 300, tag);
            h.pump();
            // Placed, or the window is mapped but not in the `Space` and a hit
            // test finds nothing where it is drawn.
            place(h, id, x);
            h.state
                .handle_request(viewport_ipc::Request::ViewFocus { id });
            h.pump();
            assert_eq!(
                h.state.focused, id,
                "the window has to hold the keyboard first"
            );
            id
        }

        /// The view the seat's keyboard focus resolves to, when it resolves to
        /// one at all.
        fn held_view(h: &Harness) -> Option<u32> {
            let keyboard = h.state.seat.get_keyboard().expect("keyboard");
            keyboard
                .current_focus()
                .and_then(|focus| h.state.views.find_by_surface(focus.surface()))
                .map(|view| view.id)
        }

        #[test]
        fn a_tap_on_a_passive_panel_leaves_the_keyboard_where_it_is() {
            let mut h = Harness::new("touch-passive");
            let id = focused_window(&mut h, "touch-passive", 0);

            // A wallpaper-shaped client over the window: a layer surface that
            // declared it wants no part of the keyboard.
            let panel = map_panel(
                &mut h,
                "passive",
                zwlr_layer_surface_v1::KeyboardInteractivity::None,
            );
            let at = Point::from((100.0, 15.0));
            let under = h.state.surface_under(at);
            assert!(
                under.as_ref().is_some_and(|(surface, _)| surface == &panel),
                "the hit test has to find the passive panel for this to test the rule"
            );

            h.state
                .focus_touch_target(under.as_ref(), at, SERIAL_COUNTER.next_serial());

            assert_eq!(
                h.state.focused, id,
                "a tap on a KeyboardInteractivity::None panel took the keyboard"
            );
            assert_eq!(
                held_view(&h),
                Some(id),
                "the keyboard moved off the window behind the panel"
            );
        }

        #[test]
        fn a_tap_on_an_interactive_panel_takes_the_keyboard() {
            let mut h = Harness::new("touch-launcher");
            focused_window(&mut h, "touch-launcher", 0);

            let panel = map_panel(
                &mut h,
                "launcher",
                zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand,
            );
            let at = Point::from((100.0, 15.0));
            let under = h.state.surface_under(at);
            assert!(under.as_ref().is_some_and(|(surface, _)| surface == &panel));

            h.state
                .focus_touch_target(under.as_ref(), at, SERIAL_COUNTER.next_serial());

            assert_eq!(
                h.state.focused, NO_VIEW,
                "a panel holding the keyboard is no view focused"
            );
            let keyboard = h.state.seat.get_keyboard().expect("keyboard");
            let held = keyboard
                .current_focus()
                .map(|focus| focus.surface().clone());
            assert_eq!(
                held,
                Some(panel),
                "an OnDemand panel asked for the keyboard on a tap"
            );
        }

        #[test]
        fn a_tap_does_not_move_the_keyboard_behind_a_lock_screen() {
            let mut h = Harness::new("touch-locked");
            let held = focused_window(&mut h, "touch-locked", 0);
            // A second window to tap on. If a locked tap resolved at all it
            // would land here, so the keys moving is the visible half of the
            // bug rather than a focus that happened to be the same one.
            let (other, ..) = h.create_and_map(400, 300, "touch-locked-other");
            h.pump();
            place(&mut h, other, 400);

            let at = Point::from((600.0, 150.0));
            let under = h.state.surface_under(at).expect("window under the tap");
            assert_ne!(
                h.state.focused, other,
                "the tapped window must not be the focused one for this to test the lock"
            );

            // What the tap would focus while unlocked. Behind a lock it is not
            // looked at at all: the lock surface is where the keyboard already
            // is, and a window under the lock screen is not a focus target.
            h.state.locked = true;
            h.state
                .focus_touch_target(Some(&under), at, SERIAL_COUNTER.next_serial());

            assert_eq!(
                h.state.focused, held,
                "a tap behind a lock screen moved the keyboard"
            );
            assert_eq!(
                held_view(&h),
                Some(held),
                "the keyboard left the window behind the lock screen"
            );
        }
    }

    #[test]
    fn override_redirect_window_of_checks_is_override_redirect() {
        let src = include_str!("tablet_touch.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn override_redirect_window_of(")
            .expect("override_redirect_window_of");
        let body = &src[start..];
        assert!(
            body.contains("x11.is_override_redirect()"),
            "override_redirect_window_of must skip managed X11 windows so touch/pen taps focus them"
        );
    }

    #[test]
    fn locked_tablet_axis_proximity_and_serials_are_guarded() {
        let src = include_str!("tablet_touch.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);

        let axis_start = src
            .find("fn on_tablet_tool_axis")
            .expect("on_tablet_tool_axis");
        let axis_end = src[axis_start..]
            .find("fn on_tablet_tool_proximity")
            .expect("on_tablet_tool_proximity after axis");
        let axis_body = &src[axis_start..axis_start + axis_end];
        let lock_idx = axis_body
            .find("if !self.locked")
            .expect("lock guard in on_tablet_tool_axis");
        let tool_axis_idx = axis_body.find("tool.axis(").expect("tool.axis call");
        assert!(
            lock_idx < tool_axis_idx,
            "tool.axis must be gated behind !self.locked"
        );

        let prox_start = axis_start + axis_end;
        let prox_end = src[prox_start..]
            .find("fn on_tablet_tool_tip")
            .expect("on_tablet_tool_tip after proximity");
        let prox_body = &src[prox_start..prox_start + prox_end];
        assert!(
            prox_body.contains("self.locked") && prox_body.contains("ProximityState::In"),
            "on_tablet_tool_proximity must guard ProximityState::In when locked"
        );
        let prox_guard = prox_body
            .find("if self.locked")
            .expect("proximity lock guard");
        let prox_in = prox_body
            .find("tool.proximity_in(")
            .expect("tool.proximity_in call");
        assert!(
            prox_guard < prox_in,
            "ProximityState::In lock guard must precede tool.proximity_in"
        );

        let tip_start = prox_start + prox_end;
        let tip_end = src[tip_start..]
            .find("fn on_tablet_tool_button")
            .expect("on_tablet_tool_button after tip");
        let tip_body = &src[tip_start..tip_start + tip_end];
        assert!(
            tip_body.contains("if !self.locked")
                && tip_body.find("if !self.locked").unwrap()
                    < tip_body.find("note_user_action_serial").unwrap(),
            "on_tablet_tool_tip must only record user-action serial while unlocked"
        );

        let btn_start = tip_start + tip_end;
        let btn_end = src[btn_start..]
            .find("fn on_touch_down")
            .expect("on_touch_down after button");
        let btn_body = &src[btn_start..btn_start + btn_end];
        assert!(
            btn_body.contains("if !self.locked")
                && btn_body.find("if !self.locked").unwrap()
                    < btn_body.find("note_user_action_serial").unwrap(),
            "on_tablet_tool_button must only record user-action serial while unlocked"
        );
    }
}
