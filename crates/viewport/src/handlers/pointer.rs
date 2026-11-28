// SPDX-License-Identifier: GPL-3.0-or-later
//
// Pointer constraints and pointer warp handlers: zwp-pointer-constraints-v1
// and wp-pointer-warp-v1.

use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use crate::state::ViewportState;

/// Pointer capture: a game asking for the cursor to stop moving.
///
/// Activated the moment it is created if the pointer is already over the
/// surface, because that is when a game asks — mid-frame, with the cursor
/// where the click was.
impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for ViewportState {
    fn new_constraint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) {
        use smithay::wayland::pointer_constraints::with_pointer_constraint;

        let over = self
            .surface_under(pointer.current_location())
            .map(|(under, _)| &under == surface)
            .unwrap_or(false);
        // Unconditional, unlike the per-motion narration: a client asks for
        // capture a handful of times in a session, and which kind it asked
        // for and whether we activated it is the first thing anyone needs to
        // know when a game cannot look around.
        use smithay::wayland::pointer_constraints::PointerConstraint;
        let kind =
            with_pointer_constraint(surface, pointer, |constraint| match constraint.as_deref() {
                Some(PointerConstraint::Locked(_)) => "lock",
                Some(PointerConstraint::Confined(_)) => "confine",
                None => "gone",
            });
        tracing::info!(
            "pointer: a client asked for a {kind}, and the cursor is {} it",
            if over { "over" } else { "not over" }
        );
        if !over {
            return;
        }
        with_pointer_constraint(surface, pointer, |constraint| {
            if let Some(constraint) = constraint {
                constraint.activate();
            }
        });
        // A capture must begin pinned to the client's own anchor. Xwayland's
        // ebb of lock/confine teardowns (its grab mirror is destroyed and
        // rebuilt during the dance — `a capture ended` 1ms after a lock was
        // observed live) means the restore alone can run at a moment when a
        // fresh capture is already starting; pinning here too guarantees the
        // baseline is exact whatever order the churn lands in.
        self.pin_cursor_to_hint(surface, pointer);
    }

    fn remove_constraint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        removed: smithay::wayland::pointer_constraints::ConstraintRemove,
    ) {
        // Leaving a constrained surface deactivates its constraint but does
        // not destroy the lock, so its final cursor hint is not ready yet.
        if matches!(
            removed,
            smithay::wayland::pointer_constraints::ConstraintRemove::PointerLeave(_)
        ) {
            return;
        }
        // The lock is over, so now the hint applies: put the cursor back
        // under the crosshair the client was drawing rather than wherever it
        // was pinned when the lock started (`src/pointer.c:104`).
        tracing::info!("pointer: a capture ended");
        // And the remembered confinement is over with it. A PointerLeave
        // above keeps the memory because the pointer may walk off and back
        // in; anything else is the capture ending for real.
        self.remembered_confinement = None;
        self.apply_cursor_position_hint(surface, pointer);
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        location: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) {
        // Recorded for the lock's end, per the protocol: the hint takes
        // effect as the cursor's place when the lock is *deactivated*.
        //
        // This is not a nicety. XWayland's warp emulator re-sends the hint
        // and commits the surface on every single relative motion event
        // while an X11 game holds the pointer, so acting on arrival with a
        // dispatched motion turned every mouse delta into an absolute
        // reposition — which is exactly what a game in GLFW's warp fallback
        // reads as "the cursor did not move", leaving the camera dead while
        // clicks still worked. The repair to that was to act silently
        // (set_location: "clients will never be notified of a location
        // hint"), and that opens the door to acting on *every* hint: the
        // stream IS the warp emulator's live anchor — where the X server's
        // sprite sits — so pinning the compositor's own cursor to it keeps
        // the cursor and the sprite in lockstep for the whole capture
        // instead of only at its end. A capture that drifts between those
        // two (churned constraint teardowns pin the hand-crept position or
        // a taken-fresh None) hands the game a recenter-baseline error it
        // credits as aim on every shot: measured (−4,−6), (−31,−11)-class
        // biases in live CS2 logs.
        //
        // The first one unconditionally, because whether Xwayland sends these
        // at all is the question; the rest only when asked, because it sends
        // one per mouse delta.
        self.cursor_position_hints += 1;
        if self.cursor_position_hints == 1
            || (crate::pointer::debug() && self.cursor_position_hints % 100 == 1)
        {
            tracing::info!(
                "pointer: hint {} wants the cursor at {location:?} when the lock ends",
                self.cursor_position_hints
            );
        }
        self.cursor_position_hint = Some((surface.clone(), location));
        self.pin_cursor_to_hint(surface, pointer);
    }
}

impl ViewportState {
    /// Where a surface-local cursor hint lands in the layout.
    ///
    /// The hint is anchored at the surface root — the placement minus the
    /// content offset, the same `render_location()` formula `Space`
    /// hit-tests and renders with. `element_geometry()`'s loc is where the
    /// *content* sits: for an X11 window whose `_GTK_FRAME_EXTENTS` carve
    /// the content out of the middle of the surface — a game's window —
    /// that is within the surface, and anchoring there plants the cursor
    /// right and down of the warp target by exactly the margin. Every
    /// capture end then hands the game that error as camera motion.
    fn hint_target(
        &self,
        surface: &WlSurface,
        hint: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Option<smithay::utils::Point<f64, smithay::utils::Logical>> {
        use smithay::wayland::seat::WaylandFocus as _;

        let origin = self
            .space
            .elements()
            .find(|window| window.wl_surface().map(|s| &*s == surface).unwrap_or(false))
            .and_then(|window| {
                self.space
                    .element_location(window)
                    .map(|location| (location - window.geometry().loc).to_f64())
            })?;
        Some(hint + origin)
    }

    /// Re-pin the compositor's cursor to a surface's hint, silently.
    ///
    /// `set_location`, never `pointer.motion`: Smithay's contract for a
    /// hint is "clients will never be notified of a location hint". The
    /// cursor keeps its place in lockstep with the warp emulator's anchor
    /// and nothing is dispatched, so no synthetic delta ever reaches a
    /// client's aim bookkeeping.
    fn pin_cursor_to_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) {
        let Some(location) = self.cursor_position_hint.as_ref().and_then(|(hinted, at)| {
            if hinted == surface {
                Some(*at)
            } else {
                None
            }
        }) else {
            return;
        };
        let Some(at) = self.hint_target(surface, location) else {
            return;
        };
        pointer.set_location(at);
        self.needs_render = true;
    }

    /// Move the cursor to a hint a lock left behind, if that surface left one.
    ///
    /// Surface-local, so it needs the window's position; a hint for a window
    /// that is gone is dropped rather than clamped to somewhere arbitrary.
    fn apply_cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
    ) {
        let Some((hinted, location)) = self.cursor_position_hint.take() else {
            return;
        };
        // A hint belongs to the surface that sent it. Another surface's lock
        // ending is not permission to use it, so put it back.
        if &hinted != surface {
            self.cursor_position_hint = Some((hinted, location));
            return;
        }
        // The restore repositions the compositor's cursor; it is not movement
        // of anyone's mouse. Smithay answers a hint exactly so:
        // PointerHandle::set_location updates where the cursor is "without
        // sending any event and without updating the focus… Clients will
        // never be notified of a location hint" (smithay
        // input/pointer/mod.rs). Dispatching a motion instead hands the
        // surface a delta of hint-minus-wherever the physical hand left the
        // cursor — measured (+31.4, +11.2) per capture in a live CS2 log,
        // always right and down of the recenter target, credited by the
        // game's event-driven aim exactly once per shot.
        let Some(at) = self.hint_target(surface, location) else {
            return;
        };
        pointer.set_location(at);
        self.needs_render = true;
    }
}

/// wp-pointer-warp: a client moving the pointer within its own surface.
///
/// Honoured only for the surface the pointer is already over, which is what
/// the protocol requires: a client that could warp the pointer onto itself
/// from anywhere could steal it from whatever the user was doing.
impl smithay::wayland::pointer_warp::PointerWarpHandler for ViewportState {
    fn warp_pointer(
        &mut self,
        surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        _pointer: smithay::reexports::wayland_server::protocol::wl_pointer::WlPointer,
        position: smithay::utils::Point<f64, smithay::utils::Logical>,
        serial: smithay::utils::Serial,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        // The enter serial this request must name. The protocol has the
        // compositor reject a warp on a serial that does not say "this
        // pointer is over me"; without the check a hovered client could move
        // the pointer at any moment, including mid-drag somewhere else.
        // `None` before the pointer has entered anything, which no serial
        // equals.
        if Some(serial) != pointer.last_enter() {
            tracing::debug!("a pointer warp with a stale enter serial is refused");
            return;
        }
        let at = pointer.current_location();
        let Some((under, origin)) = self.surface_under(at) else {
            return;
        };
        if under != surface {
            return;
        }
        // Not while locked: the lock screen is the only thing the pointer
        // may reach, and a client asking to warp it is asking to leave.
        if self.locked {
            return;
        }

        // The client's position is a point in its own surface, at `origin` in
        // the layout. Root toplevels use the layout box they are cropped to;
        // subsurfaces, popups, and layer surfaces fall back to their committed
        // logical surface size so warps on them are still bounds-checked.
        let size = self
            .views
            .find_by_surface(&surface)
            .map(|view| smithay::utils::Size::from((view.box_.width, view.box_.height)))
            .or_else(|| {
                smithay::backend::renderer::utils::with_renderer_surface_state(&surface, |state| {
                    state.surface_size()
                })
                .flatten()
            });
        let Some(to) = warp_target(origin, position, size) else {
            tracing::debug!("a pointer warp outside its surface is refused");
            return;
        };
        let under = self.surface_under(to);
        pointer.motion(
            self,
            under,
            &smithay::input::pointer::MotionEvent {
                location: to,
                serial: smithay::utils::SERIAL_COUNTER.next_serial(),
                time: smithay::backend::input::InputTime::now(),
            },
        );
        pointer.frame(self);
        self.needs_render = true;
    }
}

/// Where a `wp_pointer_warp_v1.warp_pointer` lands.
///
/// The client's `position` is a point *in its own surface*, and the surface
/// sits at `origin` in the layout — the same arithmetic
/// [`ViewportState::hint_target`] does for a lock hint. `None` for a position
/// that is not inside the surface: the protocol has the compositor reject
/// those rather than teleport the pointer wherever the arithmetic lands.
fn warp_target(
    origin: smithay::utils::Point<f64, smithay::utils::Logical>,
    position: smithay::utils::Point<f64, smithay::utils::Logical>,
    surface_size: Option<smithay::utils::Size<i32, smithay::utils::Logical>>,
) -> Option<smithay::utils::Point<f64, smithay::utils::Logical>> {
    let size = surface_size?;
    if size.w <= 0 || size.h <= 0 {
        return None;
    }
    let inside = position.x >= 0.0
        && position.y >= 0.0
        && position.x < f64::from(size.w)
        && position.y < f64::from(size.h);
    if !inside {
        return None;
    }
    Some(origin + position)
}

#[cfg(test)]
mod warp_tests {
    use super::*;
    use smithay::utils::{Point, Size};

    /// The client's position is a point in its own surface, and the surface
    /// sits at `origin`. Adding the other way — taking the pointer's current
    /// position, subtracting the origin to get back to surface-local, and
    /// then adding the target *again* — treated `position` as a delta and
    /// sent a warp on a second monitor to the first one.
    #[test]
    fn a_warp_lands_where_the_surface_names() {
        // A window at (1920, 0): the cursor is over it at (2000, 100), the
        // client asks for its own (400, 300).
        let origin = Point::from((1920.0, 0.0));
        assert_eq!(
            warp_target(
                origin,
                Point::from((400.0, 300.0)),
                Some(Size::from((800, 600)))
            ),
            Some(Point::from((2320.0, 300.0)))
        );
        // And the trivial case: a window at the origin still names global
        // coordinates through its own surface.
        assert_eq!(
            warp_target(
                Point::from((0.0, 0.0)),
                Point::from((50.0, 50.0)),
                Some(Size::from((100, 100)))
            ),
            Some(Point::from((50.0, 50.0)))
        );
    }

    /// A position outside the surface is refused: the protocol has the
    /// compositor reject it, and a client that could name a point on
    /// another window could move the pointer onto whatever it liked.
    #[test]
    fn a_position_outside_the_surface_is_refused() {
        let origin = Point::from((1920.0, 0.0));
        let size = Size::from((800, 600));
        assert_eq!(
            warp_target(origin, Point::from((850.0, 300.0)), Some(size)),
            None,
            "past the right edge"
        );
        assert_eq!(
            warp_target(origin, Point::from((-10.0, 0.0)), Some(size)),
            None,
            "before the left edge"
        );
        // Without valid committed surface bounds, fail closed so a client
        // cannot warp the pointer arbitrarily across the desktop.
        assert_eq!(
            warp_target(origin, Point::from((400.0, 300.0)), None),
            None,
            "unknown surface bounds must refuse warp"
        );
        assert_eq!(
            warp_target(origin, Point::from((0.0, 0.0)), Some(Size::from((0, 0)))),
            None,
            "degenerate surface bounds must refuse warp"
        );
    }
}
