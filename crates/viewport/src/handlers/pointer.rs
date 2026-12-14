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
        use smithay::wayland::pointer_constraints::PointerConstraint;

        let location = pointer.current_location();
        let under = self.surface_under(location);
        let over = under.as_ref().is_some_and(|(under, _)| under == surface);
        let local = under.as_ref().map(|(_, origin)| location - *origin);

        // The asked-for kind and its activation region, from the constraint
        // itself. Whether it may activate is then decided from the pointer's
        // place, the keyboard focus and the desk state — the client asking is
        // not enough.
        let (kind, exists, region_allows) =
            with_pointer_constraint(surface, pointer, |constraint| {
                let kind = match constraint.as_deref() {
                    Some(PointerConstraint::Locked(_)) => "lock",
                    Some(PointerConstraint::Confined(_)) => "confine",
                    None => "gone",
                };
                let region_allows = constraint.as_ref().is_none_or(|constraint| {
                    constraint.region().is_none_or(|region| {
                        local.is_some_and(|local| {
                            crate::input::constraint_region_allows(Some(region), local)
                        })
                    })
                });
                (kind, constraint.is_some(), region_allows)
            });

        // The window the constrained surface belongs to, and whether that
        // window is the one holding the keyboard. A surface with no view — a
        // layer surface, the shell's page — holds no capture, and an
        // unfocused window asking for the pointer must not get it.
        let owning_root = super::compositor::owning_root_surface(surface);
        let view = self.views.find_by_surface(&owning_root).map(|view| view.id);
        let focused = view.is_some_and(|view| {
            self.seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .and_then(|focus| {
                    self.views
                        .find_by_surface(focus.surface())
                        .map(|focused| focused.id)
                })
                == Some(view)
        });
        // Unconditional, unlike the per-motion narration: a client asks for
        // capture a handful of times in a session, and which kind it asked
        // for and whether we activated it is the first thing anyone needs to
        // know when a game cannot look around.
        let allowed = exists
            && may_activate_constraint(self.locked, self.overview, over, focused, region_allows);
        tracing::info!(
            "pointer: a client asked for a {kind}, and the cursor is {} it; activation {}",
            if over { "over" } else { "not over" },
            if allowed { "allowed" } else { "refused" }
        );
        if !allowed {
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
        // A hint is a lock's parting word: only a destroyed *lock* consumes
        // one. A confinement ending must not spend a hint a deactivated lock
        // left stored (the PointerLeave above keeps it for exactly the lock
        // that may still come back), or warp the cursor to it in passing.
        if matches!(
            removed,
            smithay::wayland::pointer_constraints::ConstraintRemove::Destroyed(
                smithay::wayland::pointer_constraints::PointerConstraint::Confined(_)
            )
        ) {
            self.remembered_confinement = None;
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
        // A hint is only meaningful while the lock it belongs to is active.
        // An inactive constraint — never activated, refused activation, or
        // already deactivated — could otherwise overwrite the one hint the
        // compositor stores and, through `pin_cursor_to_hint`, teleport the
        // cursor at any moment from a window nobody is using. The protocol
        // only gives a hint to a lock that holds the pointer, so an active
        // *confinement* on the same surface is not enough either.
        if !active_locked_pointer(surface, pointer) {
            tracing::trace!("pointer: ignoring a cursor hint for an inactive constraint");
            return;
        }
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
    /// Where a surface-local cursor hint lands in the layout, on the desk.
    ///
    /// The hint is anchored at the surface root — the placement minus the
    /// content offset, the same `render_location()` formula `Space`
    /// hit-tests and renders with. `element_geometry()`'s loc is where the
    /// *content* sits: for an X11 window whose `_GTK_FRAME_EXTENTS` carve
    /// the content out of the middle of the surface — a game's window —
    /// that is within the surface, and anchoring there plants the cursor
    /// right and down of the warp target by exactly the margin. Every
    /// capture end then hands the game that error as camera motion.
    ///
    /// Bounds-checked against the surface is not the same as on the desk, so
    /// the landing point is then clamped like every other client-named point
    /// (see [`crate::pointer::clamp_desk`]): a hint in the overhang of a
    /// window hung past an edge, or in a seam between monitors, would
    /// otherwise park the cursor where nothing is drawn until the mouse moved
    /// again — and the next motion clamps from that off-desk start, so it
    /// slides onto the wrong edge too.
    fn hint_target(
        &self,
        surface: &WlSurface,
        hint: smithay::utils::Point<f64, smithay::utils::Logical>,
        from: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Option<smithay::utils::Point<f64, smithay::utils::Logical>> {
        use smithay::wayland::seat::WaylandFocus as _;

        if self.locked || !hint.x.is_finite() || !hint.y.is_finite() {
            return None;
        }
        let surface_size =
            smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
                state.surface_size()
            })
            .flatten()?;
        if surface_size.w <= 0
            || surface_size.h <= 0
            || hint.x < 0.0
            || hint.y < 0.0
            || hint.x >= f64::from(surface_size.w)
            || hint.y >= f64::from(surface_size.h)
        {
            return None;
        }
        let mut sub_offset = smithay::utils::Point::<i32, smithay::utils::Logical>::default();
        let mut cur = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&cur) {
            let offset = smithay::wayland::compositor::with_states(&cur, |states| {
                states
                    .cached_state
                    .get::<smithay::wayland::compositor::SubsurfaceCachedState>()
                    .current()
                    .location
            });
            sub_offset += offset;
            cur = parent;
        }
        let owning_root = crate::handlers::compositor::owning_root_surface(&cur);
        let window = self.space.elements().find(|window| {
            window
                .wl_surface()
                .map(|s| *s == owning_root)
                .unwrap_or(false)
        })?;
        let location = self.space.element_location(window)?;
        let render_location = (location - window.geometry().loc).to_f64();
        let popup_offset = if cur != owning_root {
            smithay::desktop::PopupManager::popups_for_surface(&owning_root).find_map(
                |(popup, offset)| {
                    (popup.wl_surface() == &cur)
                        .then_some(window.geometry().loc + offset - popup.geometry().loc)
                },
            )?
        } else {
            smithay::utils::Point::default()
        };
        let window_origin = self
            .space
            .element_geometry(window)
            .map(|geometry| geometry.loc.to_f64())
            .unwrap_or_else(|| location.to_f64());
        let scale = self
            .views
            .find_by_surface(&owning_root)
            .map(|view| view.scale)
            .filter(|scale| scale.is_finite() && *scale > 0.0)
            .unwrap_or(1.0);
        let layout_pos = render_location + popup_offset.to_f64() + sub_offset.to_f64() + hint;
        let at = scale_hint_about(window_origin, layout_pos, scale);
        // The hint is inside the surface, but the surface is not obliged to be
        // entirely on a screen: half a window dragged past an edge keeps its
        // overhang, and a multi-monitor desk can have seams its monitors do
        // not meet across. Clamping to the layout slides the hint along the
        // edge of the output the pointer is on rather than parking the cursor
        // in a band where nothing is drawn — which would also mis-anchor the
        // next motion's clamp, since that reads where the pointer started.
        Some(crate::pointer::clamp_desk(
            self.space
                .outputs()
                .filter_map(|output| self.space.output_geometry(output)),
            from,
            at,
        ))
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
        // Pinning moves the cursor, so it needs the same proof the hint
        // needed to be stored: this surface holds an active *lock* on this
        // pointer right now. `new_constraint` reaches here straight after
        // activating whatever was asked for, confinement included, and a
        // confinement activating must not warp the cursor to a hint some
        // earlier lock left behind.
        if !active_locked_pointer(surface, pointer) {
            return;
        }
        let Some(location) = self.cursor_position_hint.as_ref().and_then(|(hinted, at)| {
            if hinted == surface {
                Some(*at)
            } else {
                None
            }
        }) else {
            return;
        };
        let Some(at) = self.hint_target(surface, location, pointer.current_location()) else {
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
        let Some(at) = self.hint_target(surface, location, pointer.current_location()) else {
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
        // Not while the pointer is captured either. An active constraint is
        // what holds the cursor still for a game; a warp arriving through it
        // is the client fighting its own capture, and honouring it would move
        // a cursor the client has been told is pinned. Check the surface the
        // request names and its toplevel, because the constraint is usually
        // taken out on the root while the warp may name a popup.
        let owning_root = crate::handlers::compositor::owning_root_surface(&surface);
        let captured = |target: &WlSurface| {
            smithay::wayland::pointer_constraints::with_pointer_constraint(
                target,
                &pointer,
                |constraint| constraint.is_some_and(|constraint| constraint.is_active()),
            )
        };
        if captured(&surface) || captured(&owning_root) {
            return;
        }

        // The client's position is a point in its own surface, at `screen_origin`
        // (scaled by the owning view's `scale`) in the layout. All surfaces —
        // including CSD root toplevels whose `window.geometry().loc` shifts the
        // surface relative to the window box — check bounds against their own
        // committed `surface_size`, and targets that land outside `clip` or are
        // occluded by another surface/overlay are refused rather than teleporting
        // onto whatever sits underneath.
        let scale = self
            .views
            .find_by_surface(&owning_root)
            .map(|view| view.scale)
            .filter(|scale| scale.is_finite() && *scale > 0.0)
            .unwrap_or(1.0);
        let local_at = at - origin;
        let screen_origin =
            at - smithay::utils::Point::from((local_at.x * scale, local_at.y * scale));
        let size =
            smithay::backend::renderer::utils::with_renderer_surface_state(&surface, |state| {
                state.surface_size()
            })
            .flatten();
        let Some(to) = warp_target(screen_origin, position, size, scale) else {
            tracing::debug!("a pointer warp outside its surface is refused");
            return;
        };
        // The target is inside the surface, but the surface is not obliged to
        // be entirely on a screen: half a window dragged past an edge keeps
        // its overhang, and a multi-monitor desk can have seams its monitors
        // do not meet across. Clamping the target to the output layout slides
        // the warp along the edge of the output the pointer is on instead of
        // teleporting the cursor into a band where nothing is drawn — where it
        // would vanish until the mouse moved again.
        let outputs: Vec<_> = self
            .space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output))
            .collect();
        let to = crate::pointer::clamp_warp(&outputs, at, to);
        let under = self.surface_under(to);
        if !under.as_ref().is_some_and(|(hit, _)| hit == &surface) {
            tracing::debug!("a pointer warp onto clipped or occluded target is refused");
            return;
        }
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

/// Whether `surface` currently holds an active pointer *lock* on `pointer`.
///
/// The one proof every cursor warp in this file needs. A hint request
/// arrives through a locked-pointer object Smithay built, but nothing in
/// that arrival says the lock was ever activated — activation is this
/// compositor's policy, and refusal or deactivation leaves the object
/// readable while the pointer is free. An active confinement is a different
/// object with a different promise (the cursor may move, inside a region),
/// so it does not count.
fn active_locked_pointer(
    surface: &WlSurface,
    pointer: &smithay::input::pointer::PointerHandle<ViewportState>,
) -> bool {
    use smithay::wayland::pointer_constraints::PointerConstraint;
    smithay::wayland::pointer_constraints::with_pointer_constraint(surface, pointer, |constraint| {
        constraint.is_some_and(|constraint| {
            matches!(*constraint, PointerConstraint::Locked(_)) && constraint.is_active()
        })
    })
}

/// Whether a newly requested pointer constraint may be activated now.
///
/// The protocol leaves activation to the compositor's policy; this one
/// activates only a window that holds the keyboard, on an unlocked and
/// non-overview desk, with the pointer over the surface and inside the
/// constraint's own region. Anything less would let a background client pin
/// the cursor over a window the person is not using.
fn may_activate_constraint(
    locked: bool,
    overview: bool,
    over: bool,
    focused: bool,
    in_region: bool,
) -> bool {
    !locked && !overview && over && focused && in_region
}

#[cfg(test)]
mod constraint_policy_tests {
    use super::may_activate_constraint;

    /// Activation needs every gate at once: an unlocked, non-overview desk,
    /// the pointer over the constrained surface, that window holding the
    /// keyboard, and the pointer inside the constraint's region.
    #[test]
    fn a_constraint_activates_only_for_the_focused_surface_under_the_pointer() {
        assert!(may_activate_constraint(false, false, true, true, true));
        assert!(
            !may_activate_constraint(false, false, true, false, true),
            "an unfocused window must not take the pointer"
        );
        assert!(
            !may_activate_constraint(true, false, true, true, true),
            "a locked session must not take the pointer"
        );
        assert!(
            !may_activate_constraint(false, true, true, true, true),
            "the overview must not take the pointer"
        );
        assert!(
            !may_activate_constraint(false, false, false, true, true),
            "the pointer must be over the constrained surface"
        );
        assert!(
            !may_activate_constraint(false, false, true, true, false),
            "the pointer must be inside the constraint's region"
        );
    }

    /// A cursor hint warps the pointer, so both places that can move it —
    /// storing/pinning a hint on arrival, and pinning at activation — must
    /// first prove the surface holds an active *lock*, not merely some
    /// constraint. A `ViewportState` cannot be built in a unit test, so the
    /// invariant is read off the sources it is written in, like the
    /// lock-gate walks elsewhere.
    #[test]
    fn a_hint_is_only_honoured_under_an_active_lock() {
        let src = include_str!("pointer.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);

        let helper = src
            .find("fn active_locked_pointer(")
            .expect("the lock proof");
        let helper_body = &src[helper..helper + 700];
        assert!(
            helper_body.contains("PointerConstraint::Locked(_)")
                && helper_body.contains("is_active()"),
            "only an active lock counts — an active confinement does not"
        );

        let pin = src.find("fn pin_cursor_to_hint(").expect("the pin");
        let pin_body = &src[pin..pin + 1200];
        assert!(
            pin_body.contains("active_locked_pointer(surface, pointer)"),
            "pinning must ask for the lock proof before it warps"
        );
        assert!(
            pin_body
                .find("active_locked_pointer(surface, pointer)")
                .unwrap()
                < pin_body.find("pointer.set_location(at)").unwrap(),
            "the proof comes before the warp"
        );

        let hint = src
            .find("fn cursor_position_hint(")
            .expect("the hint handler");
        let hint_body = &src[hint..hint + 900];
        assert!(
            hint_body.contains("active_locked_pointer(surface, pointer)"),
            "a hint for an inactive constraint is refused before it is stored"
        );
    }
}

fn scale_hint_about(
    origin: smithay::utils::Point<f64, smithay::utils::Logical>,
    point: smithay::utils::Point<f64, smithay::utils::Logical>,
    scale: f64,
) -> smithay::utils::Point<f64, smithay::utils::Logical> {
    smithay::utils::Point::from((
        origin.x + (point.x - origin.x) * scale,
        origin.y + (point.y - origin.y) * scale,
    ))
}

/// Where a `wp_pointer_warp_v1.warp_pointer` lands.
///
/// The client's `position` is a point *in its own surface*, and the surface
/// sits at `origin` in the layout drawn at `scale`. `None` for a position
/// that is not inside the surface: the protocol has the compositor reject
/// those rather than teleport the pointer wherever the arithmetic lands.
fn warp_target(
    origin: smithay::utils::Point<f64, smithay::utils::Logical>,
    position: smithay::utils::Point<f64, smithay::utils::Logical>,
    surface_size: Option<smithay::utils::Size<i32, smithay::utils::Logical>>,
    scale: f64,
) -> Option<smithay::utils::Point<f64, smithay::utils::Logical>> {
    let size = surface_size?;
    if size.w <= 0 || size.h <= 0 {
        return None;
    }
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let inside = position.x >= 0.0
        && position.y >= 0.0
        && position.x < f64::from(size.w)
        && position.y < f64::from(size.h);
    if !inside {
        return None;
    }
    Some(origin + smithay::utils::Point::from((position.x * scale, position.y * scale)))
}

#[cfg(test)]
mod warp_tests {
    use super::*;
    use smithay::utils::{Point, Rectangle, Size};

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
                Some(Size::from((800, 600))),
                1.0,
            ),
            Some(Point::from((2320.0, 300.0)))
        );
        // Scaled window (0.5): surface-local (400, 300) lands at origin + (200, 150).
        assert_eq!(
            warp_target(
                origin,
                Point::from((400.0, 300.0)),
                Some(Size::from((800, 600))),
                0.5,
            ),
            Some(Point::from((2120.0, 150.0)))
        );
        // And the trivial case: a window at the origin still names global
        // coordinates through its own surface.
        assert_eq!(
            warp_target(
                Point::from((0.0, 0.0)),
                Point::from((50.0, 50.0)),
                Some(Size::from((100, 100))),
                1.0,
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
            warp_target(origin, Point::from((850.0, 300.0)), Some(size), 1.0),
            None,
            "past the right edge"
        );
        assert_eq!(
            warp_target(origin, Point::from((-10.0, 0.0)), Some(size), 1.0),
            None,
            "before the left edge"
        );
        // Without valid committed surface bounds, fail closed so a client
        // cannot warp the pointer arbitrarily across the desktop.
        assert_eq!(
            warp_target(origin, Point::from((400.0, 300.0)), None, 1.0),
            None,
            "unknown surface bounds must refuse warp"
        );
        assert_eq!(
            warp_target(
                origin,
                Point::from((0.0, 0.0)),
                Some(Size::from((0, 0))),
                1.0
            ),
            None,
            "degenerate surface bounds must refuse warp"
        );
    }

    #[test]
    fn a_warp_onto_a_dead_seam_lands_on_the_output_the_pointer_is_on() {
        // Two monitors 10px apart, so the band x 1920..1930 is on no screen.
        // A window at x=1500, 800 wide overhangs the first monitor, and its
        // surface-local (425, 300) is layout (1925, 300) — inside the
        // surface, inside no output. Honoured as-is the cursor is teleported
        // into the gap and disappears.
        let outputs = [
            Rectangle::new((0, 0).into(), (1920, 1080).into()),
            Rectangle::new((1930, 0).into(), (1920, 1080).into()),
        ];
        let to = warp_target(
            Point::from((1500.0, 0.0)),
            Point::from((425.0, 300.0)),
            Some(Size::from((800, 600))),
            1.0,
        )
        .expect("inside the surface");
        assert_eq!(to, Point::from((1925.0, 300.0)));
        assert_eq!(
            crate::pointer::clamp_warp(&outputs, Point::from((1600.0, 300.0)), to),
            Point::from((1919.0, 300.0)),
            "the warp slides back onto the monitor it came from"
        );
    }

    /// A cursor-position hint is bounds-checked against its own surface, not
    /// against the desk: a window hung past an edge keeps its overhang, so a
    /// hint inside the surface can name a point on no output. `hint_target`
    /// lands the hint (`scale_hint_about`) and then clamps it with the rule
    /// ordinary motion and client warps obey, so the cursor does not come to
    /// rest where nothing is drawn — and the next motion, which clamps from
    /// where the pointer started, is not mis-anchored off-desk either.
    #[test]
    fn a_hint_that_lands_off_the_desk_is_clamped_onto_it() {
        // Two monitors 10px apart: x 1920..1930 is on no screen. A window at
        // x=1500, 800 wide overhangs the first monitor, and the hint's
        // surface-local (425, 300) is layout (1925, 300) — inside the
        // surface, inside no output.
        let outputs = [
            Rectangle::new((0, 0).into(), (1920, 1080).into()),
            Rectangle::new((1930, 0).into(), (1920, 1080).into()),
        ];
        let at = scale_hint_about(
            Point::from((1500.0, 0.0)),
            Point::from((1500.0, 0.0)) + Point::from((425.0, 300.0)),
            1.0,
        );
        assert_eq!(at, Point::from((1925.0, 300.0)));
        assert_eq!(
            crate::pointer::clamp_desk(outputs.iter().copied(), Point::from((1600.0, 300.0)), at),
            Point::from((1919.0, 300.0)),
            "the hint slides back onto the monitor the pointer was on"
        );
        // A hint that already names a point on the desk is left exactly where
        // it is: clamping is the fallback, not a shift of every hint.
        let on_desk = scale_hint_about(
            Point::from((1500.0, 0.0)),
            Point::from((1500.0, 0.0)) + Point::from((100.0, 300.0)),
            1.0,
        );
        assert_eq!(
            crate::pointer::clamp_desk(
                outputs.iter().copied(),
                Point::from((1600.0, 300.0)),
                on_desk
            ),
            on_desk
        );
    }
}
