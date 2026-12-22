// SPDX-License-Identifier: GPL-3.0-or-later
//
// Pointer lock/confinement resolution, shared pointer motion landing, and
// per-output dirty-tracking for cursor movement.

use smithay::backend::input::InputTime;
use smithay::input::pointer::MotionEvent;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};
use smithay::wayland::compositor::RectangleKind;

use crate::state::{HitStack, ViewportState};
use crate::views::NO_VIEW;

/// How many rectangles [`ConfineRects`] keeps inline before spilling to the
/// heap. A confinement region names one rectangle per area it draws — one for
/// the windowed game, two for a map widget beside its legend — so four covers
/// what regions actually are and leaves the spill for whatever else a client
/// dreams up.
const CONFINE_RECTS_INLINE: usize = 4;

/// How many add/subtract operations a confinement region may name before it is
/// not treated as a region at all.
///
/// `wl_region.add` is uncapped, and this region is resolved afresh on every
/// pointer motion while a constraint is active — so its size is work the
/// client chooses for the compositor, once per mouse event: a hundred thousand
/// `add` calls turn a gaming mouse's event stream into a loop that copies and
/// scans them all, thousands of times a second. A confinement region names one
/// rectangle per area it draws (one for the windowed game, two for a map widget
/// beside its legend), so a region past this many is not a shape being
/// described. Such a region falls back to the whole surface below — which is
/// what a client that names no region at all already gets, so it grants
/// nothing new — for the price of one rectangle per motion.
///
/// The check is on the region's length, which is O(1): an oversized region
/// costs a comparison, not a walk. `CONFINE_RECTS_INLINE` is far below this
/// bound on purpose — the bound is about how much a client can make the
/// pointer path do, and the inline buffer is about how much a real region
/// needs.
const MAX_CONFINE_REGION_OPERATIONS: usize = 64;

/// A confinement's rectangles, kept off the heap in the shapes regions
/// actually have.
///
/// `pointer_constraint` resolves the region on every pointer motion while a
/// constraint is active, and this code treats that path as what it is: a
/// gaming mouse sends thousands of events a second, so a freshly collected
/// `Vec` per event — two, counting the `vec![bbox]` of the regionless path —
/// is a steady stream of allocations for data that almost always holds one
/// rectangle. Inline until it does not, and the per-motion cost is nothing.
/// A cache keyed by surface was the other option and needs invalidating on
/// every region commit and constraint change from handlers this file does not
/// own; this cannot go stale.
///
/// The heap side is bounded by [`MAX_CONFINE_REGION_OPERATIONS`]: no region
/// that reaches this type is larger than that, so what a client can put here
/// to be copied and scanned per motion has a ceiling.
#[derive(Debug, PartialEq)]
pub(super) struct ConfineRects {
    inline: [Rectangle<i32, Logical>; CONFINE_RECTS_INLINE],
    len: usize,
    /// Once the inline buffer overflows, every rectangle lives here instead.
    spill: Vec<Rectangle<i32, Logical>>,
}

impl ConfineRects {
    fn new() -> Self {
        Self {
            inline: [Rectangle::new((0, 0).into(), (0, 0).into()); CONFINE_RECTS_INLINE],
            len: 0,
            spill: Vec::new(),
        }
    }

    fn push(&mut self, rect: Rectangle<i32, Logical>) {
        if self.spill.is_empty() && self.len < CONFINE_RECTS_INLINE {
            self.inline[self.len] = rect;
        } else {
            if self.spill.is_empty() {
                // One spill, not one per rectangle: the inline buffer is
                // copied across once and only the heap sees the rest.
                self.spill.extend_from_slice(&self.inline[..self.len]);
            }
            self.spill.push(rect);
        }
        self.len += 1;
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn as_slice(&self) -> &[Rectangle<i32, Logical>] {
        if self.spill.is_empty() {
            &self.inline[..self.len]
        } else {
            &self.spill
        }
    }
}

impl std::ops::Deref for ConfineRects {
    type Target = [Rectangle<i32, Logical>];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// The region a confined pointer is held inside, the surface's screen origin in
/// layout coordinates, and the view's thumbnail/canvas scale.
///
/// All three are needed together because the region is in the client's
/// unscaled surface-local coordinates while `move_pointer` steps in layout
/// coordinates.
pub(super) type Confinement = (ConfineRects, Point<f64, Logical>, f64);

/// The last confinement a motion resolved: its surface, its screen origin in
/// layout coordinates, the view scale it was built against, and its
/// surface-local region. The fallback for the window where a constraint is
/// being rebuilt; see `ViewportState::pointer_constraint`.
pub struct RememberedConfinement {
    pub surface: WlSurface,
    pub origin: Point<f64, Logical>,
    pub scale: f64,
    pub region: Vec<Rectangle<i32, Logical>>,
    /// Where the window the region belongs to sat in the space when the region
    /// was resolved.
    ///
    /// The region's rectangles are surface-local, so they travel with the
    /// window; `origin` does not. Keeping the two apart is what lets
    /// `pointer::still_anchored` notice a window that has been moved out from
    /// under a held pointer — otherwise the memory confines the cursor to a
    /// box the window has left.
    pub window: Option<Point<i32, Logical>>,
}

fn sanitize_view_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn scale_about(
    origin: Point<f64, Logical>,
    point: Point<f64, Logical>,
    scale: f64,
) -> Point<f64, Logical> {
    Point::from((
        origin.x + (point.x - origin.x) * scale,
        origin.y + (point.y - origin.y) * scale,
    ))
}

impl ViewportState {
    /// Note a pointer motion in the capture narration, whatever moved it.
    ///
    /// What the compositor believes about capture right now is the one thing
    /// the symptom cannot tell you, and this is where that belief is kept.
    /// It runs before the lock check in every caller — a locked pointer is
    /// itself a state worth narrating — and it counts every motion, not only
    /// a mouse's: the injected and absolute paths once skipped all of this,
    /// and a remote session could move the cursor for hours while the debug
    /// story claimed nothing was moving at all.
    ///
    /// `from` and `delta` are where the pointer was and what it was told to
    /// move by, both in layout coordinates; the log line wants them as they
    /// arrived rather than after clamping, because the interesting case is
    /// the one at the edge. `over_surface` is whether that starting position
    /// hit a client, and is passed as the bool it is consumed as: the hit
    /// test itself belongs to the caller, which needs it for the relative
    /// event and should not pay for it twice.
    ///
    /// Every change of state unconditionally — there are a handful in a
    /// session and each one matters. The running commentary only when asked,
    /// because a gaming mouse sends thousands of these a second.
    pub(super) fn note_pointer_motion(
        &mut self,
        from: Point<f64, Logical>,
        delta: Point<f64, Logical>,
        locked: bool,
        confine_to: Option<&Confinement>,
        over_surface: bool,
    ) {
        self.pointer_motions += 1;
        // The state as a constant, so the comparison costs nothing: this runs
        // for every motion event a gaming mouse sends and a string built to
        // be thrown away is a string built thousands of times a second. How
        // many rectangles the confinement has is worth having in the line and
        // is therefore formatted where the line is, not here.
        let state: &'static str = if locked {
            "locked"
        } else if confine_to.is_some() {
            "confined"
        } else {
            "free"
        };
        let changed = self.pointer_capture.as_deref() != Some(state);
        if changed {
            self.pointer_capture = Some(state.to_owned());
        }
        if changed || (crate::pointer::debug() && self.pointer_motions % 100 == 1) {
            let over = if over_surface {
                "a surface"
            } else {
                "the shell"
            };
            match confine_to.as_ref().filter(|_| !locked) {
                Some((region, _, _)) => tracing::info!(
                    "pointer: delta {delta:?} at {from:?}, confined to {} rect(s), over {over}",
                    region.len()
                ),
                None => {
                    tracing::info!("pointer: delta {delta:?} at {from:?}, {state}, over {over}")
                }
            }
        }
    }

    /// The one tail every relative pointer motion shares: clamp to the
    /// monitors, hold the confinement, land the pointer, drag what is being
    /// dragged, tell the shell.
    ///
    /// The caller has already sent the relative event, noted the event with
    /// [`ViewportState::note_pointer_motion`], and given up when the pointer
    /// is locked — those differ per device and stay above. What is below the
    /// lock check was the same three times over, copy-pasted, and drifting
    /// apart is exactly the fate copies meet; here is the one place it
    /// cannot.
    ///
    /// `from` and `delta` are where the pointer was and what it was told to
    /// move by, both in layout coordinates; the clamp wants them as they
    /// arrived, because the interesting case is the one at the edge.
    ///
    pub(super) fn move_pointer(
        &mut self,
        from: Point<f64, Logical>,
        delta: Point<f64, Logical>,
        confine_to: Option<&Confinement>,
        time: InputTime,
    ) {
        let stack = self.hit_stack();
        self.move_pointer_in(from, delta, confine_to, time, &stack);
    }

    /// The same motion with the event's window stack already resolved, so the
    /// surface under the new point and the follow-mouse window test share one
    /// traversal with the `surface_under(from)` the caller took.
    pub(super) fn move_pointer_in(
        &mut self,
        from: Point<f64, Logical>,
        delta: Point<f64, Logical>,
        confine_to: Option<&Confinement>,
        time: InputTime,
        stack: &HitStack,
    ) {
        // The caller has a pointer by definition — every one of them gave up
        // already when there was none — so this cannot fail.
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };

        // Walked rather than collected: this is the pointer-motion path, and
        // `clamp` reads the geometries in one pass.
        let mut pos = crate::cursor::clamp(
            self.space
                .outputs()
                .filter_map(|o| self.space.output_geometry(o)),
            from,
            from + delta,
        );

        // Confinement: still moves, but may not leave the region the client
        // nominated — a windowed game, or a map widget.
        if let Some((region, origin, scale)) = confine_to {
            let local = Point::from(((pos.x - origin.x) / *scale, (pos.y - origin.y) / *scale));
            if let Some(snapped) = crate::pointer::confine(region, local) {
                pos = *origin + Point::from((snapped.x * *scale, snapped.y * *scale));
            }
        }

        let serial = SERIAL_COUNTER.next_serial();
        let under = self.surface_under_in(pos, stack);
        let on_shell = under.is_none();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.drag_to(pos);
        self.shell_pointer_motion(pos, on_shell, time.millis());
        // The cursor moved, and only the screens it moved between can have
        // changed. Ask for exactly those, unless the mapping cannot be
        // trusted; see `mark_pointer_outputs_dirty`.
        if !self.mark_pointer_outputs_dirty(pointer.is_grabbed(), from, pos) {
            self.needs_render = true;
        }

        // Focus follows the pointer: give the keyboard to whichever window
        // the pointer is now over, subject to the distance threshold. Not
        // while locked, while dragging, while the overview is up, or while
        // hovering a shell overlay or Top/Overlay layer surface — those
        // are the same gates the click-to-focus path uses.
        //
        // "While dragging" is the one the click path never has to test for
        // itself: a Mod4 move or resize is not a grab (this compositor starts
        // that gesture, so there is no client grab for `is_grabbed` to see),
        // and the press that began it is swallowed by the gesture before the
        // click path runs. So this block is all that is left to take the
        // keyboard, and letting it is a window deactivated on every crossing
        // the drag makes, and the desk's focus left wherever the hand finished.
        if self.follow_mouse
            && !self.locked
            && !pointer.is_grabbed()
            && self.pointer_drag.is_none()
            && !self.overview
            && !crate::pointer::over_overlay(&self.shell_overlays.hits, pos)
            && self.layer_hit_at(pos, true).is_none()
        {
            let threshold = self.follow_mouse_threshold;
            if threshold > 0.0 {
                if let Some(last) = self.follow_mouse_pos {
                    let dx = pos.x - last.x;
                    let dy = pos.y - last.y;
                    if (dx * dx + dy * dy).sqrt() < threshold {
                        return;
                    }
                }
            }
            if let Some(window) = self.window_under_in(pos, stack) {
                // The hover test is inset, not the click test: this block is
                // the only caller that asks, and the click, wheel and drag
                // paths call `window_under` directly — the user aimed at what
                // they clicked, so a decoration margin still takes the hit.
                // `window_under_in` itself is shared with the click path and is
                // left alone for exactly that reason. A point in the margin
                // answers "no window under", which the threshold logic below
                // already treats as not-yet-arrived: `follow_mouse_pos`
                // stays where it was, so focus only changes when the pointer
                // is genuinely inside the window.
                if self.follow_mouse_shrink > 0.0
                    && !ViewportState::inside_shrunk(
                        stack.bbox_of(&window).unwrap_or_default(),
                        pos,
                        self.follow_mouse_shrink,
                    )
                {
                    return;
                }
                let id = self
                    .views
                    .iter()
                    .find(|v| v.window == window)
                    .map(|v| v.id)
                    .unwrap_or(NO_VIEW);
                if id != self.focused && id != NO_VIEW {
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        if let Some(focus) =
                            crate::keyboard_focus::KeyboardFocus::for_window(&window)
                        {
                            let serial = SERIAL_COUNTER.next_serial();
                            keyboard.set_focus(self, Some(focus), serial);
                            self.activate_view(id);
                            self.notify_focus(id);
                        }
                    }
                }
                self.follow_mouse_pos = Some(pos);
            }
        }
    }

    /// Ask for a frame on just the screens a pointer motion changed.
    ///
    /// A cursor is drawn on every output whose geometry contains the pointer
    /// and nowhere else, so moving it can only damage the screen it left —
    /// which has to erase the old image — and the screen it landed on, which
    /// has to draw the new. The line this replaces set `needs_render` instead,
    /// which `render_if_needed` turns into a frame on *every* output, so a
    /// 1000 Hz mouse recomposited the whole desk for a cursor that is on one
    /// screen (two, for the frame it crosses a seam).
    ///
    /// `mark_output_dirty` names an output this backend can render and also
    /// dirties the mirror sinks fed from it — a sink is not in the `Space`,
    /// so the point lookup above cannot see it. It falls back to `needs_render`
    /// itself for an output with no CRTC.
    ///
    /// Returns false when asking for every output is the safe answer: a
    /// nested or headless session has no crtcs to name; a grab or a shell drag
    /// may have something besides the cursor moving with the motion; and a
    /// motion whose endpoints name no screen at all is not a cursor picture
    /// this can promise to repair.
    fn mark_pointer_outputs_dirty(
        &mut self,
        grabbed: bool,
        from: Point<f64, Logical>,
        to: Point<f64, Logical>,
    ) -> bool {
        if self.udev.is_none()
            || grabbed
            || self.pointer_drag.is_some()
            || !self.shell_grabbed_buttons.is_empty()
        {
            return false;
        }
        // Cloned before marking: `mark_output_dirty` needs the state mutably
        // and `output_under` borrows the `Space`.
        let from_out = self.space.output_under(from).next().cloned();
        let to_out = self.space.output_under(to).next().cloned();
        if from_out.is_none() && to_out.is_none() {
            return false;
        }
        if let Some(output) = &from_out {
            self.mark_output_dirty(output);
        }
        if let Some(output) = &to_out {
            if Some(output) != from_out.as_ref() {
                self.mark_output_dirty(output);
            }
        }
        true
    }

    /// Whether the surface under the pointer has captured it, and to what.
    ///
    /// Returns whether the pointer is locked, and the region it is confined to
    /// with the surface's origin in layout coordinates — the region is
    /// surface-local and the pointer is not. `from` is where the pointer is,
    /// needed for the remembered-confinement fallback below.
    pub(super) fn pointer_constraint(
        &mut self,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        under: Option<&(
            WlSurface,
            smithay::utils::Point<f64, smithay::utils::Logical>,
        )>,
        from: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> (bool, Option<Confinement>) {
        use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraint};

        let Some((surface, origin)) = under else {
            return self.remembered_constraint(from);
        };
        let root = crate::handlers::compositor::root_surface(surface);
        let owning_root = crate::handlers::compositor::owning_root_surface(surface);
        let root_view = self.views.find_by_surface(&owning_root);
        let scale = sanitize_view_scale(root_view.map_or(1.0, |v| v.scale));
        let in_popup = root != owning_root;

        // A rule that confines the pointer to this window holds it inside the
        // window's box while the window is focused — Hyprland's confine_pointer,
        // for keeping a game's cursor on its monitor without the client asking
        // for a constraint of its own. The region is the whole box at the
        // window's origin, the same shape a regionless client confine resolves
        // to below. A client's own lock still wins: confining the cursor by
        // rule is not leave to override a lock the client negotiated.
        if !in_popup {
            if let Some(view) = root_view {
                if view.rule_confine_pointer && self.focused == view.id {
                    let client_locked = with_pointer_constraint(surface, pointer, |constraint| {
                        constraint.is_some_and(|c| {
                            c.is_active() && matches!(&*c, PointerConstraint::Locked(_))
                        })
                    });
                    if !client_locked {
                        if let Some(bbox) = self.space.element_bbox(&view.window) {
                            if bbox.size.w > 0 && bbox.size.h > 0 {
                                let window_origin = self
                                    .space
                                    .element_geometry(&view.window)
                                    .map(|g| g.loc.to_f64())
                                    .unwrap_or_else(|| bbox.loc.to_f64());
                                let screen_origin =
                                    scale_about(window_origin, bbox.loc.to_f64(), scale);
                                let mut rects = ConfineRects::new();
                                rects.push(Rectangle::from_size(bbox.size));
                                return (false, Some((rects, screen_origin, scale)));
                            }
                        }
                    }
                }
            }
        }

        let mut locked = false;
        // `None`: no active confinement. `Some(None)`: confined to the whole
        // surface. `Some(Some(rects))`: confined to those rectangles.
        let mut confined: Option<Option<ConfineRects>> = None;
        let held = root_view.map(|view| view.id);
        // No view, no capture: a layer surface, a shell page, an
        // override-redirect menu has no window to hold the keyboard, so
        // `may_capture` has nobody to answer for — and `new_constraint`
        // already refuses those (`focused` needs a view). Treating the
        // absence as permission let this motion path activate on its own
        // what creation had refused.
        let may_capture = held.is_some_and(|held| self.may_capture(held));
        // Surface-local, which is what `from - origin` is: the origin
        // `surface_under` returns is the fictive one that makes the
        // subtraction the surface's own coordinates at any view scale. A
        // constraint activates only where its region allows, not merely
        // because the pointer is somewhere over the surface.
        let local = from - *origin;
        with_pointer_constraint(surface, pointer, |constraint| {
            let Some(constraint) = constraint else {
                return;
            };
            let in_region = constraint_region_allows(constraint.region(), local);
            // A constraint that exists but has not been activated does not
            // apply: activation is what the client is told about, and acting
            // before it would capture a pointer the client is not expecting.
            let (activate, apply) =
                resolve_constraint_activation(constraint.is_active(), may_capture, in_region);
            if activate {
                constraint.activate();
            }
            if !apply {
                // An active constraint this motion will not enforce is
                // ended here, not left standing: `end_capture_if_keyboard_left`
                // only reaches the constraint on the pointer's current focus
                // surface, and a focus move that never re-examined the stack
                // left this one active in Smithay's state while the client
                // went on believing the pointer pinned. Deactivating sends
                // the `unlocked`/`unconfined` the client is owed, and a
                // later return of focus re-activates through the inactive arm.
                if constraint.is_active() {
                    constraint.deactivate();
                }
                return;
            }
            match &*constraint {
                PointerConstraint::Locked(_) => locked = true,
                PointerConstraint::Confined(confined_constraint) => {
                    // The additive rectangles, or nothing — which below means
                    // the whole surface, not "no confinement". See
                    // `confinement_rects` for both halves of that.
                    confined = Some(
                        confined_constraint
                            .region()
                            .and_then(|region| confinement_rects(&region.rects)),
                    );
                }
            }
        });

        // Recover the surface's true screen-space origin (constant across
        // motion inside `surface`) by undoing the fictive offset `surface_under`
        // returned for `view.scale != 1.0`.
        let local_at = from - *origin;
        let screen_origin = from - Point::from((local_at.x * scale, local_at.y * scale));

        // The whole-surface bounding box is computed here, outside the
        // `with_pointer_constraint` call, and must stay here: that closure
        // runs while holding the surface's data lock, and
        // `bbox_from_surface_tree` takes the same lock again for every
        // surface in the tree — including this one. Locking it twice on one
        // thread deadlocks the whole compositor on the first pointer event
        // after a client asks for a regionless confine, and every XWayland
        // confinement arrives that way (`xwl_seat_confine_pointer` passes
        // NULL), so it is the first mouse move in any captured X11 game.
        let confine = confined.map(|rects| {
            let region = rects.unwrap_or_else(|| {
                let bbox = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0));
                // A surface with nothing committed to it has no area, and
                // confining to that would pin the cursor to a corner. Leave
                // it free instead.
                let mut rects = ConfineRects::new();
                if !bbox.is_empty() {
                    rects.push(bbox);
                }
                rects
            });
            (region, screen_origin, scale)
        });

        if let Some((region, screen_origin, scale)) =
            confine.as_ref().filter(|(region, _, _)| !region.is_empty())
        {
            // Remember the last good confinement. Xwayland's grab mirror is
            // destroyed and rebuilt mid-capture, and a motion landing in the
            // rebuild window resolves to no confinement at all — which used
            // to hand a confined cursor a free move and let it cross onto
            // the next monitor at the output edge.
            // The region itself is part of the identity, not only its
            // anchor: a client that recommits a different region on the
            // same surface, at the same origin and scale, must supersede
            // the remembered one — otherwise the rebuild-window fallback
            // below keeps confining to the box the client just replaced.
            let remembered = self.remembered_confinement.as_ref().is_some_and(|rem| {
                rem.surface == *surface
                    && rem.origin == *screen_origin
                    && (rem.scale - *scale).abs() < f64::EPSILON
                    && rem.region.as_slice() == region.as_slice()
            });
            if !remembered {
                // Which window the region belongs to, so a later motion can
                // tell that the window has been moved out from under it.
                let window = root_view.and_then(|view| self.space.element_location(&view.window));
                self.remembered_confinement = Some(RememberedConfinement {
                    surface: surface.clone(),
                    origin: *screen_origin,
                    scale: *scale,
                    region: region.to_vec(),
                    window,
                });
            }
            (locked, confine)
        } else {
            let (_locked, remembered) = self.remembered_constraint(from);
            (locked, remembered)
        }
    }

    /// The confinement to hold when this motion resolves to none.
    ///
    /// The last region a motion confined to, while the pointer is still
    /// inside it. Once the pointer has genuinely left that region — the
    /// window moved, the cursor crossed outside by other means — the
    /// memory stops applying on its own: freedom to leave is the normal
    /// case, and this exists only for the brief window where the
    /// constraint is being rebuilt, not as a second capture.
    fn remembered_constraint(
        &self,
        from: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> (bool, Option<Confinement>) {
        use smithay::reexports::wayland_server::Resource as _;

        let Some(rem) = self.remembered_confinement.as_ref() else {
            return (false, None);
        };
        if !rem.surface.is_alive() {
            return (false, None);
        }
        let root = crate::handlers::compositor::owning_root_surface(&rem.surface);
        let Some(view) = self.views.find_by_surface(&root) else {
            return (false, None);
        };
        if !view.mapped
            || !view.visible
            || view.minimized
            || self.space.element_location(&view.window).is_none()
            || !self.may_capture(view.id)
            || (sanitize_view_scale(view.scale) - rem.scale).abs() > 1e-6
        {
            return (false, None);
        }
        if !crate::pointer::still_anchored(rem.window, self.space.element_location(&view.window))
            || !crate::pointer::region_contains(&rem.region, rem.origin, rem.scale, from)
        {
            // The window has moved out from under the region, or the pointer
            // has left it. Either way the memory is a box nothing is in any
            // more, and holding it would trap the cursor where the window used
            // to be. The client's live constraint, if it still exists, is
            // resolved afresh at the window's new origin on the next motion.
            return (false, None);
        }
        // The memory is the answer the client last agreed to. A locked
        // pointer never leaves this path carrying a lock — while locked the
        // cursor does not move at all, which is the early return above this
        // call — so reporting confinement here cannot turn a lock into a
        // move.
        let mut rects = ConfineRects::new();
        for rect in &rem.region {
            rects.push(*rect);
        }
        (false, Some((rects, rem.origin, rem.scale)))
    }
}

/// Decide whether a pointer constraint should be activated and whether its
/// lock/confinement should be applied to the current motion event.
///
/// An inactive constraint whose activation is refused by `may_capture` or by
/// its own region must not be applied either — otherwise the cursor stays
/// pinned to an unfocused surface without ever sending `locked`/`confined` to
/// the client. An already-active one is no exception: `may_capture` is
/// re-asked on every motion, because the keyboard moves without the pointer
/// doing so (a shortcut, a shell-driven focus change), and enforcing a lock
/// the keyboard has left would pin the cursor over a window nobody is using
/// until something else happened to re-examine it. Region is the one gate an
/// active constraint does not re-ask: being outside the region is exactly
/// the motion confinement exists to snap back.
fn resolve_constraint_activation(
    is_active: bool,
    may_capture: bool,
    in_region: bool,
) -> (bool, bool) {
    if !may_capture {
        (false, false)
    } else if is_active {
        (false, true)
    } else if in_region {
        (true, true)
    } else {
        (false, false)
    }
}

/// Whether a constraint's activation region allows the pointer at `local`.
///
/// `local` is a point in the surface's own coordinates. `None` is the whole
/// surface (the protocol falls back to the input region when no region is
/// given). A region uses `RegionAttributes::contains`'s ordered add/subtract
/// semantics, with the same two whole-surface fallbacks [`confinement_rects`]
/// gives a shape it cannot trust: no additive rectangle (an empty region, or
/// only subtractions — "this surface minus a hole") and more than
/// [`MAX_CONFINE_REGION_OPERATIONS`] rectangles. Either would otherwise make
/// activation impossible rather than merely permissive.
pub(crate) fn constraint_region_allows(
    region: Option<&smithay::wayland::compositor::RegionAttributes>,
    local: Point<f64, Logical>,
) -> bool {
    let Some(region) = region else {
        return true;
    };
    if region.rects.len() > MAX_CONFINE_REGION_OPERATIONS {
        return true;
    }
    if region.rects.is_empty()
        || !region
            .rects
            .iter()
            .any(|(kind, _)| matches!(kind, RectangleKind::Add))
    {
        return true;
    }
    let point: Point<i32, Logical> = Point::from((local.x.floor() as i32, local.y.floor() as i32));
    region.contains(point)
}

/// The rectangles a confinement region holds, or `None` when it holds none
/// and the whole surface is meant.
///
/// The additive rectangles only. A region may also subtract, but a hole in a
/// confinement region has no sensible edge to snap a cursor to — and no client
/// asks for one. Ignoring the subtractions confines to slightly more than was
/// asked, which is the safe direction: the cursor stays inside the surface
/// either way.
///
/// `None` is not "confine to nothing": a region whose rectangles are all
/// subtractions — "this surface, minus this hole" — legally means the whole
/// surface minus the holes, and an additive set of nothing has to fall back
/// to the surface's bounding box. Returning an empty list instead (what this
/// replaced) wrapped it in `Some`, skipped that fallback, and left
/// `pointer::confine` with nothing to confine to at all — so the client that
/// asked for a hole in its confinement got no confinement and the pointer
/// left the surface entirely, the opposite of both the request and the safe
/// direction above.
///
/// A region with more than [`MAX_CONFINE_REGION_OPERATIONS`] rectangles is
/// the second case of that same fallback, and for the same reason: the whole
/// surface is a superset of every region on it, so resolving to it can only
/// confine to more than was asked — never trap the cursor outside the client's
/// own surface, and never spend per-motion work scaling with the client's
/// `wl_region.add` loop. See that constant.
fn confinement_rects(rects: &[(RectangleKind, Rectangle<i32, Logical>)]) -> Option<ConfineRects> {
    if rects.len() > MAX_CONFINE_REGION_OPERATIONS {
        return None;
    }
    let mut additive = ConfineRects::new();
    for (kind, rect) in rects {
        if matches!(kind, RectangleKind::Add) {
            additive.push(*rect);
        }
    }
    (!additive.is_empty()).then_some(additive)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A recommitted region on the same surface supersedes the remembered
    /// one: the memory's identity includes the rectangles, not only the
    /// anchor they hang from. Without the region in the check, a client
    /// that shrank its confinement kept the old, larger box as the
    /// rebuild-window fallback.
    #[test]
    fn a_recommitted_region_replaces_the_remembered_one() {
        let src = include_str!("constraints.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("let remembered = self.remembered_confinement")
            .expect("the remembered-confinement check");
        let body = &src[start..start + 700];
        assert!(
            body.contains("rem.region.as_slice() == region.as_slice()"),
            "the remembered check must compare the region, not only surface, \
             origin and scale"
        );
    }

    /// "This surface, minus this hole" is a legal confinement region, and it
    /// confines to the surface.
    ///
    /// Only subtractive rectangles leave nothing additive to name, and that
    /// used to resolve to an empty list wrapped in `Some` — which skipped the
    /// whole-surface fallback and handed `pointer::confine` nothing to confine
    /// to, so the pointer left the surface entirely: no confinement at all,
    /// the opposite of what the client asked for.
    #[test]
    fn a_subtract_only_region_falls_back_to_the_whole_surface() {
        let hole = (RectangleKind::Subtract, rect(10, 10, 50, 50));
        assert_eq!(
            confinement_rects(&[hole]),
            None,
            "no additive rectangle means the surface, not nothing"
        );
        assert_eq!(
            confinement_rects(&[]),
            None,
            "a committed region with no rectangles is the surface too"
        );
    }

    #[test]
    fn a_confinement_keeps_its_additive_rectangles_and_ignores_holes() {
        let rects = confinement_rects(&[
            (RectangleKind::Add, rect(0, 0, 100, 100)),
            (RectangleKind::Subtract, rect(10, 10, 50, 50)),
        ])
        .expect("the additive rectangle");
        // Ignoring the subtraction confines to slightly more than was asked —
        // the safe direction, and the only one with an edge to snap a cursor
        // to.
        assert_eq!(rects.as_slice(), &[rect(0, 0, 100, 100)]);
    }

    /// A region sized by the client is per-motion work: this resolves the whole
    /// of it on every event, and `wl_region.add` is uncapped. Past the bound
    /// the region is not a shape, so it resolves to the whole surface — the
    /// regionless answer — instead of to a hundred thousand rectangles copied
    /// and scanned for every mouse event.
    #[test]
    fn an_oversized_region_falls_back_to_the_whole_surface() {
        let rects: Vec<(RectangleKind, Rectangle<i32, Logical>)> = (0..100_000)
            .map(|i| (RectangleKind::Add, rect(i % 1000, i / 1000, 1, 1)))
            .collect();
        assert_eq!(
            confinement_rects(&rects),
            None,
            "an oversized region is the surface, not a per-motion memcpy"
        );
    }

    /// The bound counts the client's whole region, not just its additions, and
    /// it is reached exactly: everything up to it still confines to its own
    /// rectangles, so no real region loses its shape to the cap.
    #[test]
    fn a_region_at_the_bound_keeps_its_shape() {
        let mut rects: Vec<(RectangleKind, Rectangle<i32, Logical>)> = (0
            ..MAX_CONFINE_REGION_OPERATIONS - 1)
            .map(|i| (RectangleKind::Subtract, rect(i as i32, 0, 1, 1)))
            .collect();
        rects.push((RectangleKind::Add, rect(0, 0, 100, 100)));
        let resolved = confinement_rects(&rects).expect("at the bound, still a region");
        assert_eq!(resolved.as_slice(), &[rect(0, 0, 100, 100)]);
        // One operation more than the bound is one too many.
        rects.push((RectangleKind::Subtract, rect(0, 0, 1, 1)));
        assert_eq!(confinement_rects(&rects), None);
    }

    #[test]
    fn refused_inactive_pointer_constraint_is_neither_activated_nor_applied() {
        assert_eq!(
            resolve_constraint_activation(false, false, true),
            (false, false)
        );
        assert_eq!(
            resolve_constraint_activation(false, true, true),
            (true, true)
        );
        assert_eq!(
            resolve_constraint_activation(true, false, true),
            (false, false),
            "an active constraint the keyboard has left is not enforced either: \
             may_capture is re-asked on every motion, or a shortcut moving \
             focus pins the cursor over a window nobody is using"
        );
        assert_eq!(
            resolve_constraint_activation(true, true, true),
            (false, true)
        );
        // Outside the constraint's own region it does not activate, whatever
        // the keyboard says.
        assert_eq!(
            resolve_constraint_activation(false, true, false),
            (false, false)
        );
        assert_eq!(
            resolve_constraint_activation(false, false, false),
            (false, false)
        );
        // An already-active constraint stays applied: its region is what
        // `confine` snaps the cursor back to.
        assert_eq!(
            resolve_constraint_activation(true, true, false),
            (false, true)
        );
    }

    #[test]
    fn an_activation_region_only_allows_points_inside_it() {
        let region = smithay::wayland::compositor::RegionAttributes {
            rects: vec![
                (RectangleKind::Add, rect(0, 0, 100, 100)),
                (RectangleKind::Subtract, rect(10, 10, 50, 50)),
            ],
        };
        assert!(constraint_region_allows(
            Some(&region),
            Point::from((5.0, 5.0))
        ));
        assert!(
            !constraint_region_allows(Some(&region), Point::from((20.0, 20.0))),
            "a point in a subtracted hole is outside the region"
        );
        assert!(
            !constraint_region_allows(Some(&region), Point::from((150.0, 5.0))),
            "a point past the far edge is outside"
        );
        // No region is the whole surface, and the two shapes confinement
        // treats as the whole surface do the same for activation.
        assert!(constraint_region_allows(None, Point::from((999.0, 999.0))));
        let subtract_only = smithay::wayland::compositor::RegionAttributes {
            rects: vec![(RectangleKind::Subtract, rect(10, 10, 50, 50))],
        };
        assert!(constraint_region_allows(
            Some(&subtract_only),
            Point::from((999.0, 999.0))
        ));
        let empty = smithay::wayland::compositor::RegionAttributes { rects: vec![] };
        assert!(constraint_region_allows(
            Some(&empty),
            Point::from((999.0, 999.0))
        ));
    }

    #[test]
    fn scaled_confinement_snaps_without_coordinate_drift() {
        let screen_origin = Point::from((100.0, 200.0));
        let scale = 0.5;
        let region = [rect(0, 0, 200, 100)];
        // Attempt move past far edge in screen space: covers [100..200, 200..250).
        let candidate: Point<f64, Logical> = Point::from((400.0, 400.0));
        let local = Point::from((
            (candidate.x - screen_origin.x) / scale,
            (candidate.y - screen_origin.y) / scale,
        ));
        let snapped = crate::pointer::confine(&region, local).expect("clamped");
        let landed = screen_origin + Point::from((snapped.x * scale, snapped.y * scale));
        assert_eq!(landed, Point::from((199.5, 249.5)));
        assert!(crate::pointer::region_contains(
            &region,
            screen_origin,
            scale,
            landed
        ));
    }
}
