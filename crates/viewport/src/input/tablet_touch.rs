// SPDX-License-Identifier: GPL-3.0-or-later
//
// Tablet tool and touchscreen event handlers, absolute coordinate mapping,
// and touch/tip focus routing.

use smithay::backend::input::{InputBackend, InputTime};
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
        let under = self.surface_under(position);
        let time = event.time();
        let tool = self.seat.tablet_seat().get_tool(&event.tool());

        // The pointer moves too: a tablet is also how the cursor gets
        // around, and a client with no tablet support still sees it.
        // Through `pointer_absolute_to` like every other absolute path,
        // so a pen is subject to the same lock, confinement, clamping
        // and drag tracking as a mouse — a raw `pointer.motion` here
        // handed absolute positions to a client that had locked the
        // pointer, and moved the cursor while the session was locked.
        self.pointer_absolute_to(position, time);

        if let Some(tool) = tool {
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
            smithay::backend::input::TabletToolTipState::Up => tool.up(
                self,
                &smithay::input::tablet::tool::UpEvent { serial, time },
            ),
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
        let time = event.time();
        tool.button(
            self,
            &smithay::input::tablet::tool::ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                button: event.button(),
                state: event.button_state(),
                time,
            },
        );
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
        touch.up(
            self,
            &smithay::input::touch::UpEvent {
                slot: event.slot(),
                serial: SERIAL_COUNTER.next_serial(),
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
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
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
    pub(super) fn focus_touch_target(
        &mut self,
        under: Option<&(WlSurface, Point<f64, Logical>)>,
        at: Point<f64, Logical>,
        serial: Serial,
    ) {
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
        let owning_root = crate::handlers::compositor::owning_root_surface(surface);
        let root = crate::handlers::compositor::root_surface(surface);
        let view = self
            .views
            .find_by_surface(&owning_root)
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
}
