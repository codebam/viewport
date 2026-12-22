// SPDX-License-Identifier: GPL-3.0-or-later
//
// Assembly of one output frame and its cursor elements.

use super::*;

struct X11CaptureRedactionId(smithay::backend::renderer::element::Id);

/// The cached answer to whether an override-redirect X11 popup is related to
/// one of the desk's private windows, and the view set it was answered for.
/// Lives on the popup's user data beside [`X11CaptureRedactionId`].
struct X11PopupRelated(std::cell::Cell<Option<(ViewStamp, bool)>>);

/// A fingerprint of the window list that moves whenever "is this popup
/// related to a private window?" could change its answer.
///
/// Three plain-field reads per view: the highest view id, how many views
/// there are, and how many of them are private (`capture_allowed` false).
/// Every insert mints an id above every id before it — `Views::insert` counts
/// up — so an insert moves the highest id even when it replaces a removed
/// view; a remove with no insert beside it moves the count; and a
/// capture-policy flip moves the private count. A matching stamp therefore
/// means no window has come, gone, or turned private since the answer was
/// computed, which is every event the answer depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewStamp {
    newest: u32,
    views: usize,
    private: usize,
    /// Order-independent fingerprint of the private view ids so flipping two
    /// views in opposite directions still invalidates cached popup relations.
    private_fingerprint: u64,
}

impl ViewStamp {
    /// From `(id, capture_allowed)` per view, as the frame path reads them
    /// off the list.
    fn of(views: impl Iterator<Item = (u32, bool)>) -> Self {
        let mut stamp = Self {
            newest: 0,
            views: 0,
            private: 0,
            private_fingerprint: 0,
        };
        for (id, capture_allowed) in views {
            stamp.newest = stamp.newest.max(id);
            stamp.views += 1;
            if !capture_allowed {
                stamp.private += 1;
                // SplitMix64 mixing step summed wrappingly: associative and
                // commutative, so set membership changes move the stamp even
                // when `private` count stays constant.
                let mut z = u64::from(id).wrapping_add(0x9e37_79b9_7f4a_7c15);
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^= z >> 31;
                stamp.private_fingerprint = stamp.private_fingerprint.wrapping_add(z);
            }
        }
        stamp
    }
}

/// The cursor image that is actually drawable.
///
/// A client may destroy the surface it set as its cursor without setting a new
/// one: Smithay only puts the default image back when the pointer focus
/// changes, so `cursor_status` (and `tablet_cursor_status`) can keep naming a
/// `WlSurface` that no longer exists. The hotspot lookup and the renderer both
/// walk that surface, and Smithay's `with_states`/`with_surfaces_surface_tree`
/// reach into its state and panic in `lock_user_data`'s unwrap. Fail closed to
/// the ordinary pointer image instead of walking a dead object.
fn live_cursor_image(
    status: smithay::input::pointer::CursorImageStatus,
) -> smithay::input::pointer::CursorImageStatus {
    live_cursor_image_when(status, smithay::utils::IsAlive::alive)
}

/// The same decision, with the liveness answer passed in.
///
/// The seam exists for the test below: a `WlSurface` that has been destroyed
/// cannot be built without a Wayland connection, and `IsAlive::alive` itself
/// unwraps the surface's user data, so the test hands in the answer.
fn live_cursor_image_when(
    status: smithay::input::pointer::CursorImageStatus,
    alive: impl Fn(&WlSurface) -> bool,
) -> smithay::input::pointer::CursorImageStatus {
    match status {
        smithay::input::pointer::CursorImageStatus::Surface(surface) if !alive(&surface) => {
            smithay::input::pointer::CursorImageStatus::default_named()
        }
        status => status,
    }
}

/// Where a surface cursor is drawn relative to the pointer, in physical
/// pixels.
///
/// The hotspot comes straight from the client and may be `i32::MIN`, and the
/// pointer may be anywhere; folding the two together must clamp rather than
/// overflow. `push_cursor` negates the result and saturates too, so the worst
/// case is a cursor as close to the pointer as `i32` can name.
fn cursor_surface_offset(
    hotspot: Point<i32, Logical>,
    scale: f64,
    at: Point<i32, Physical>,
) -> Point<i32, Physical> {
    let hotspot: Point<f64, Logical> = hotspot.to_f64();
    let hotspot: Point<i32, Physical> = hotspot.to_physical(scale).to_i32_round();
    (
        hotspot.x.saturating_sub(at.x),
        hotspot.y.saturating_sub(at.y),
    )
        .into()
}

fn effective_opacity(
    base: f32,
    rule: f32,
    active: bool,
    fullscreen: bool,
    policy: Option<&viewport_ipc::event::Opacity>,
) -> f32 {
    let finite_nonneg = |v: f32, fallback: f32| {
        if v.is_finite() && v >= 0.0 {
            v
        } else {
            fallback
        }
    };
    let global = policy
        .map(|policy| {
            let v = if fullscreen {
                policy.fullscreen
            } else if active {
                policy.active
            } else {
                policy.inactive
            };
            if v.is_finite() && v >= 0.0 {
                v.min(f64::from(f32::MAX)) as f32
            } else {
                1.0
            }
        })
        .unwrap_or(1.0);
    let base = finite_nonneg(base, 1.0).min(1.0);
    let rule = finite_nonneg(rule, 1.0);
    let product = base * rule * global;
    if product.is_finite() {
        product.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Compute output-local physical redaction bounds for a `!capture_allowed`
/// window using wide `i64` coordinate arithmetic so an extreme subsurface or
/// bounding box on an offset monitor cannot overflow `i32`.
fn redaction_bounds(
    bbox: Rectangle<i32, Logical>,
    clip: Option<Rectangle<i32, Logical>>,
    frame: Option<viewport_ipc::geometry::Box>,
    output_geometry: Rectangle<i32, Logical>,
    origin: Point<i32, Physical>,
    scale: f64,
    window_scale: f64,
) -> Rectangle<i32, Physical> {
    let mut x1 = i64::from(bbox.loc.x);
    let mut y1 = i64::from(bbox.loc.y);
    let mut x2 = x1 + i64::from(bbox.size.w.max(0));
    let mut y2 = y1 + i64::from(bbox.size.h.max(0));

    if let Some(clip) = clip {
        let cx1 = i64::from(clip.loc.x);
        let cy1 = i64::from(clip.loc.y);
        let cx2 = cx1 + i64::from(clip.size.w.max(0));
        let cy2 = cy1 + i64::from(clip.size.h.max(0));
        x1 = x1.max(cx1);
        y1 = y1.max(cy1);
        x2 = x2.min(cx2);
        y2 = y2.min(cy2);
        if x2 <= x1 || y2 <= y1 {
            x1 = 0;
            y1 = 0;
            x2 = 0;
            y2 = 0;
        }
    }

    if let Some(frame) = frame {
        if frame.width > 0 && frame.height > 0 {
            let fx1 = i64::from(frame.x);
            let fy1 = i64::from(frame.y);
            let fx2 = fx1 + i64::from(frame.width);
            let fy2 = fy1 + i64::from(frame.height);
            if x2 <= x1 || y2 <= y1 {
                x1 = fx1;
                y1 = fy1;
                x2 = fx2;
                y2 = fy2;
            } else {
                x1 = x1.min(fx1);
                y1 = y1.min(fy1);
                x2 = x2.max(fx2);
                y2 = y2.max(fy2);
            }
        }
    }

    if x2 <= x1 || y2 <= y1 {
        return Rectangle::default();
    }

    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let window_scale = if window_scale.is_finite() && window_scale > 0.0 {
        window_scale
    } else {
        1.0
    };

    // Translate into output-local coordinates in f64 (avoiding `i32` overflow
    // when a subsurface sits at `i32::MIN` on an offset monitor), apply
    // output scale and optional overview thumbnail scaling, then clip to the
    // physical output rectangle.
    let mut px1 = ((x1 - i64::from(output_geometry.loc.x)) as f64) * scale;
    let mut py1 = ((y1 - i64::from(output_geometry.loc.y)) as f64) * scale;
    let mut px2 = ((x2 - i64::from(output_geometry.loc.x)) as f64) * scale;
    let mut py2 = ((y2 - i64::from(output_geometry.loc.y)) as f64) * scale;

    if (window_scale - 1.0).abs() > f64::EPSILON {
        let ox = f64::from(origin.x);
        let oy = f64::from(origin.y);
        px1 = ox + (px1 - ox) * window_scale;
        py1 = oy + (py1 - oy) * window_scale;
        px2 = ox + (px2 - ox) * window_scale;
        py2 = oy + (py2 - oy) * window_scale;
    }

    let raw_out_w = (f64::from(output_geometry.size.w.max(0)) * scale).round();
    let raw_out_h = (f64::from(output_geometry.size.h.max(0)) * scale).round();
    let max_w = if raw_out_w.is_finite() {
        crate::render::clamp_f64_i32(raw_out_w).max(0)
    } else {
        i32::MAX
    };
    let max_h = if raw_out_h.is_finite() {
        crate::render::clamp_f64_i32(raw_out_h).max(0)
    } else {
        i32::MAX
    };
    let clamp_coord = |v: f64, limit: i32| -> i32 {
        if v.is_nan() {
            0
        } else if v.is_infinite() {
            if v.is_sign_positive() {
                limit
            } else {
                0
            }
        } else {
            crate::render::clamp_f64_i32(v.round()).clamp(0, limit)
        }
    };
    let rx1 = clamp_coord(px1, max_w);
    let ry1 = clamp_coord(py1, max_h);
    let rx2 = clamp_coord(px2, max_w);
    let ry2 = clamp_coord(py2, max_h);
    if rx2 <= rx1 || ry2 <= ry1 {
        return Rectangle::default();
    }
    Rectangle::new((rx1, ry1).into(), (rx2 - rx1, ry2 - ry1).into())
}

fn placed_layer_bounds(
    location: Point<i32, Physical>,
    tree: Rectangle<i32, Logical>,
    scale: f64,
) -> Rectangle<i32, Physical> {
    if tree.is_empty() {
        return Rectangle::default();
    }
    // Popup placement and its surface size round separately. Their combined
    // edge can be one pixel beyond a once-scaled logical bbox, so cover that
    // rounding margin on every side rather than risking one private pixel.
    let x1 = (f64::from(tree.loc.x) * scale)
        .floor()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let x1 = x1.saturating_sub(1);
    let y1 = (f64::from(tree.loc.y) * scale)
        .floor()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let y1 = y1.saturating_sub(1);
    let right = (i64::from(tree.loc.x) + i64::from(tree.size.w.max(0))) as f64;
    let bottom = (i64::from(tree.loc.y) + i64::from(tree.size.h.max(0))) as f64;
    let x2 = (right * scale)
        .ceil()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let x2 = x2.saturating_add(1);
    let y2 = (bottom * scale)
        .ceil()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let y2 = y2.saturating_add(1);
    Rectangle::new(
        (location.x.saturating_add(x1), location.y.saturating_add(y1)).into(),
        (x2.saturating_sub(x1).max(0), y2.saturating_sub(y1).max(0)).into(),
    )
}

/// Whether a window's footprint reaches this output.
///
/// The footprint is the window's whole surface tree *and its popups* —
/// `Window::bbox_with_popups` — because a menu, a tooltip or a subsurface is
/// allowed to hang past the toplevel it belongs to, across the seam, onto the
/// monitor beside it. Asking the per-output question about the toplevel's own
/// geometry dropped the window from that output and cut the overhang off at
/// the screen edge, so the part of the menu that crossed had nowhere to be
/// drawn.
///
/// `footprint` is relative to the window's surface origin and `layout` is that
/// same window's geometry in space coordinates, so `layout.loc - origin` is
/// what puts the footprint in space coordinates — the shift Smithay's
/// `Space::element_bbox` makes. Done in `i64`: a footprint at one end of the
/// logical space summed with an origin at the other leaves `i32`, and a wrap
/// would land it on an output it never reaches.
fn footprint_reaches_output(
    footprint: Rectangle<i32, Logical>,
    origin: Point<i32, Logical>,
    layout: Rectangle<i32, Logical>,
    output_geometry: Rectangle<i32, Logical>,
) -> bool {
    let dx = i64::from(layout.loc.x) - i64::from(origin.x);
    let dy = i64::from(layout.loc.y) - i64::from(origin.y);
    let x1 = i64::from(footprint.loc.x) + dx;
    let y1 = i64::from(footprint.loc.y) + dy;
    let x2 = x1 + i64::from(footprint.size.w.max(0));
    let y2 = y1 + i64::from(footprint.size.h.max(0));
    let ox1 = i64::from(output_geometry.loc.x);
    let oy1 = i64::from(output_geometry.loc.y);
    let ox2 = ox1 + i64::from(output_geometry.size.w.max(0));
    let oy2 = oy1 + i64::from(output_geometry.size.h.max(0));
    x1 < ox2 && ox1 < x2 && y1 < oy2 && oy1 < y2
}

impl ViewportState {
    /// Resolve every mapped window once for the presented round: its layout
    /// in the space, its popup-inclusive footprint, and its live popup list.
    ///
    /// `Space::element_geometry` is a linear scan of the whole element list
    /// and `Window::bbox_with_popups` walks every popup's surface tree, so
    /// asking per output per frame made a multi-monitor desk O(outputs x
    /// windows^2) with a popup tree walk for each entry. The snapshot is
    /// handed to `frame_for` and `render::build` through
    /// [`FadeSnapshot::windows`].
    fn round_window_snapshot(&self) -> Vec<crate::fade::RoundWindow> {
        use smithay::desktop::utils::bbox_from_surface_tree;
        use smithay::desktop::PopupManager;
        use smithay::wayland::seat::WaylandFocus as _;

        let mut round = Vec::new();
        for window in self.space.elements().rev() {
            let Some(layout) = self.space.element_geometry(window) else {
                continue;
            };
            let origin = window.geometry().loc;
            let surface = window.wl_surface();
            let popups: Vec<_> = surface
                .as_ref()
                .map(|surface| PopupManager::popups_for_surface(surface).collect())
                .unwrap_or_default();
            // The same footprint `Window::bbox_with_popups` computes, from
            // the popup list already in hand rather than walking it twice.
            let mut footprint = window.bbox();
            if surface.is_some() {
                for (popup, location) in &popups {
                    let offset = origin + *location - popup.geometry().loc;
                    footprint = footprint.merge(bbox_from_surface_tree(popup.wl_surface(), offset));
                }
            }
            let mut space_bbox = footprint;
            space_bbox.loc += layout.loc - origin;
            round.push(crate::fade::RoundWindow {
                window: window.clone(),
                layout,
                origin,
                footprint,
                space_bbox,
                popups,
            });
        }
        round
    }

    /// Notice a commit that may have changed a popup tree.
    ///
    /// Only an `xdg_popup` commit can map a popup, move it, or change what it
    /// covers; an ordinary toplevel or subsurface commit leaves the popup
    /// fade map as it was. The pre-commit hook installed in `new_surface`
    /// calls this beside the barrier notice, so the fadePopups walk in
    /// `advance_fades` is refreshed on popup commits without scanning every
    /// window's popup tree on every frame.
    pub(crate) fn note_popup_commit(&mut self, surface: &WlSurface) {
        if smithay::wayland::compositor::get_role(surface)
            == Some(smithay::wayland::shell::xdg::XDG_POPUP_ROLE)
        {
            self.fades.note_popup_commit();
        }
    }

    /// Advance every time-based fade and ghost exactly once, for the round
    /// about to be presented, and snapshot the eased values every
    /// `frame_for` build in the round reads.
    ///
    /// This used to live inside `frame_for`, which runs once per output and
    /// once per screencopy/portal build, so one presented round sampled
    /// `Instant::now()` N times (each head's fade at a slightly different
    /// instant), pruned popups against the output being built (restarting
    /// the other heads' fades), and set the global `needs_render` — so one
    /// head's fade, or a capture build, recomposited the whole desk.
    ///
    /// Called only where a frame is presented: `render_if_needed` (the DRM
    /// round), `udev::render`/`on_vblank`'s round, the winit redraw, and the
    /// headless tick before it services captures. Capture builds
    /// (`render_output_into`, `read_output_pixels_with`, `desk_elements`)
    /// never call it; they read the last presented round's snapshot, which is
    /// empty — targets, fully drawn — before the first round.
    ///
    /// Dirties only the outputs a still-animating fade is visible on
    /// (`mark_output_dirty`), and arms the frame clock, so an idle desk with
    /// a fading window keeps presenting at the refresh rate until the fade
    /// settles — without asking every head to recomposite for one head's fade.
    pub(crate) fn advance_fades(&mut self) {
        use smithay::reexports::wayland_server::Resource as _;

        // Outputs a still-animating fade is visible on, collected first:
        // `mark_output_dirty` needs `&mut self`, and the walks below borrow
        // the views immutably.
        let mut dirty: Vec<Output> = Vec::new();
        let note = |output: &Output, dirty: &mut Vec<Output>| {
            if !dirty.iter().any(|seen| seen == output) {
                dirty.push(output.clone());
            }
        };

        // Expire spent ghosts once, before any output samples them.
        self.expire_ghosts();

        // One window/popup snapshot for the whole round, before any output's
        // frame is built or a fade walk needs the popups.
        let round_windows = self.round_window_snapshot();

        let focused = self.focused;
        let opacity_policy = self.config.opacity.as_ref();
        let motion = self.config.motion.as_ref();
        let mut dim: std::collections::HashMap<u32, f32> = Default::default();
        let mut dim_in_flight = false;
        if self.fades.dim_needs_walk(motion) {
            for view in self.views.iter() {
                let target = effective_opacity(
                    view.opacity,
                    view.rule_opacity,
                    view.id == focused,
                    view.wants_fullscreen(),
                    opacity_policy,
                );
                let (opacity, animating) = self.fades.animated_dim_opacity(view.id, target, motion);
                if animating {
                    dim_in_flight = true;
                    for output in self.space.outputs_for_element(&view.window) {
                        note(&output, &mut dirty);
                    }
                }
                // A missing key is drawn at its target by `frame_for`, so
                // only a value that actually differs needs an entry.
                if (opacity - target).abs() > f32::EPSILON {
                    dim.insert(view.id, opacity);
                }
            }
            // Every live view was walked; anything left in the tracker
            // belongs to a window that is gone.
            let live = &self.views;
            self.fades.prune_dim(|id| live.get(id).is_some());
        }

        let mut popups: std::collections::HashMap<ObjectId, f32> = Default::default();
        let mut popups_in_flight = false;
        let popup_now = std::time::Instant::now();
        let popups_needed = self.fades.popups_need_walk(motion, popup_now);
        self.fades.take_popup_dirty();
        if popups_needed {
            // The live set is every window's popups from the round snapshot:
            // the fade map is global state, advanced once here rather than
            // against one output.
            //
            // Keyed by the surface's `ObjectId`, not its `protocol_id()`:
            // every client numbers its objects from 1, so two clients' popups
            // routinely share a numeric id and one would overwrite the
            // other's fade. `ObjectId` carries the client and the object's
            // serial, so it is unique across the desk.
            let mut live_popups: std::collections::HashSet<ObjectId> =
                std::collections::HashSet::new();
            for window in &round_windows {
                for (popup, _) in &window.popups {
                    let id = popup.wl_surface().id();
                    live_popups.insert(id.clone());
                    let (alpha, animating) = self.fades.popup_fade_alpha(id.clone(), motion);
                    if animating {
                        popups_in_flight = true;
                        for output in self.space.outputs_for_element(&window.window) {
                            note(&output, &mut dirty);
                        }
                    }
                    if alpha < 1.0 {
                        popups.insert(id, alpha);
                    }
                }
            }
            self.fades.prune_popups(|id| live_popups.contains(id));
        }

        // Ghosts still fading (or closes still awaiting a snapshot) keep
        // their outputs presenting.
        if !self.ghosts.is_empty() || !self.closing_views.is_empty() {
            for output in self.space.outputs() {
                let Some(geometry) = self.space.output_geometry(output) else {
                    continue;
                };
                let ghost_hit = self.ghosts.iter().any(|ghost| {
                    geometry.overlaps(
                        smithay::utils::Rectangle::<i32, smithay::utils::Logical>::new(
                            ghost.location.to_i32_round(),
                            ghost.size,
                        ),
                    )
                });
                let closing_hit = self.closing_views.iter().any(|closing| {
                    geometry.overlaps(
                        smithay::utils::Rectangle::<i32, smithay::utils::Logical>::new(
                            (closing.box_.x, closing.box_.y).into(),
                            (closing.box_.width, closing.box_.height).into(),
                        ),
                    )
                });
                if ghost_hit || closing_hit {
                    note(output, &mut dirty);
                }
            }
        }

        self.fade_snapshot = crate::fade::FadeSnapshot {
            dim,
            popups: std::sync::Arc::new(popups),
            windows: round_windows,
        };

        if dim_in_flight
            || popups_in_flight
            || !self.ghosts.is_empty()
            || !self.closing_views.is_empty()
        {
            self.arm_frame_clock();
            for output in dirty {
                self.mark_output_dirty(&output);
            }
        }
    }

    pub fn frame_for(&mut self, output: &Output) -> crate::render::Frame {
        use smithay::wayland::seat::WaylandFocus as _;
        use smithay::wayland::shell::wlr_layer::Layer;

        let Some(output_geometry) = self.space.output_geometry(output) else {
            return crate::render::Frame::default();
        };
        let raw_scale = output.current_scale().fractional_scale();
        let scale = if raw_scale.is_finite() && raw_scale > 0.0 {
            raw_scale
        } else {
            1.0
        };

        // Layer surfaces in front-to-back protocol order. z_index only orders
        // peers in the same protocol layer; map position breaks ties exactly as
        // Smithay hit testing does, with the newest mapping in front.
        let mut layers = Vec::new();
        {
            let map = smithay::desktop::layer_map_for_output(output);
            for (mapped_at, layer) in map.layers().enumerate() {
                let Some(geometry) = map.layer_geometry(layer) else {
                    continue;
                };
                let location = geometry.loc.to_f64().to_physical(scale).to_i32_round();
                let snapshot = crate::layer::snapshot(layer, &self.layer_rules);
                let output_bounds = Rectangle::<i32, Physical>::from_size(
                    output_geometry
                        .size
                        .to_f64()
                        .to_physical(scale)
                        .to_i32_round(),
                );
                let bounds = placed_layer_bounds(location, layer.bbox_with_popups(), scale)
                    .intersection(output_bounds)
                    .unwrap_or_default();
                let protocol_layer = layer.layer();
                layers.push((
                    mapped_at,
                    protocol_layer,
                    crate::render::LayerFrame {
                        layer: layer.clone(),
                        location,
                        policy: snapshot.policy,
                        capture_redaction: (snapshot.capture_redaction_id, bounds),
                    },
                ));
            }
        }
        layers.sort_by(|left, right| {
            crate::layer::stacking_order(
                (left.1, left.2.policy.z_index, left.0),
                (right.1, right.2.policy.z_index, right.0),
            )
        });
        let (mut layers_above, mut layers_below) = (Vec::new(), Vec::new());
        for (_, protocol_layer, frame) in layers {
            match protocol_layer {
                Layer::Overlay | Layer::Top => layers_above.push(frame),
                Layer::Background | Layer::Bottom => layers_below.push(frame),
            }
        }

        // What the private-popup answer below is cached against: one cheap
        // pass over the window list per frame, against the per-popup scan it
        // replaces.
        let views_stamp = ViewStamp::of(
            self.views
                .iter()
                .map(|view| (view.id, view.capture_allowed)),
        );

        // Front to back, which is the order the renderer draws in and the
        // order `Frame::windows` is documented to be in. Smithay's space
        // yields the other way round — bottom of the stack first — so taking
        // it as it comes drew the stack inside out: whatever had just been
        // raised went to the back. Two windows that never overlap look
        // identical either way, which is why a tiling desktop hid this and a
        // floating or maximised window over a tiled one did not.
        //
        // fadeDim: the eased opacities were sampled once for this presented
        // round by `advance_fades` — see `fade_snapshot`. This builder only
        // reads them: it runs once per output and once per capture build, so
        // advancing here sampled the clock N times per round, restarted the
        // other heads' popup fades by pruning against one output, and set
        // the global `needs_render` from a screencopy build.
        let focused = self.focused;
        let opacity_policy = self.config.opacity.as_ref();
        let dim_opacities = &self.fade_snapshot.dim;
        // Whether this frame still owes the next one a fade step: a dim ease
        // or popup arrival still running, recorded beside the ghost list
        // below and carried on the `Frame` for the presenting backend to
        // pace. `advance_fades` advanced those once for the presented round,
        // so the builder asks the tracker whether another step is owed
        // rather than advancing anything itself — that is the whole point of
        // the snapshot.
        let mut fade_in_flight = self
            .fades
            .any_in_flight(self.config.motion.as_ref(), std::time::Instant::now());
        let windows: Vec<_> = self
            .fade_snapshot
            .windows
            .iter()
            .filter_map(|entry| {
                let window = &entry.window;
                let layout = entry.layout;
                // Off this output entirely: drawing it would cost a texture
                // bind for something wholly clipped away. What has to be on
                // this output is the popup-inclusive footprint, not the
                // toplevel: a menu hanging over the seam belongs to both
                // outputs, and asking about the window alone left the half
                // that crossed undrawn. Both were resolved once for the
                // round by `round_window_snapshot`.
                if !footprint_reaches_output(entry.footprint, entry.origin, layout, output_geometry)
                {
                    return None;
                }
                let view = window
                    .wl_surface()
                    .as_deref()
                    .and_then(|surface| self.views.find_by_surface(surface));
                if layout.is_empty() || view.is_some_and(|v| !v.mapped) {
                    return None;
                }
                let logical_clip = view.and_then(|view| view.clip).map(|clip| {
                    Rectangle::<i32, Logical>::new(
                        (clip.x, clip.y).into(),
                        (clip.width, clip.height).into(),
                    )
                });
                // Which output the shell drew this window on, kept before the
                // placement shadows it: the frame below is only drawn on that
                // one. See `render::frame_on_output`.
                let drawn_on_this_output =
                    crate::render::frame_on_output(logical_clip, output_geometry);
                let (location, clip) = crate::render::window_placement(
                    window,
                    layout,
                    output_geometry,
                    logical_clip,
                    scale,
                );

                // The shell's border for this window, where it has said one
                // has to be drawn above whatever is underneath — as four
                // sides around the hole rather than one rectangle over it.
                //
                // The ids are the view's own, and there is nowhere else to get
                // them: a border side is one element frame after frame, and an
                // element whose id changes is an element the damage tracker
                // believes is new. A window with no view has no border to
                // draw, so this is also the only branch that needs any — four
                // fresh ids were minted per window per output per frame for
                // the case that never reaches them.
                let overlay: Vec<_> = view
                    .filter(|_| drawn_on_this_output)
                    .and_then(|view| {
                        view.frame
                            .map(|frame| (frame, view.box_, view.scale, &view.overlay_ids))
                    })
                    .map(|(frame, hole, drawn_at, overlay_ids)| {
                        crate::render::border_sides(frame, hole, drawn_at)
                            .into_iter()
                            .zip(overlay_ids.iter().cloned())
                            .filter_map(|(side, id)| {
                                // Held to this output: see `overlay_side` for
                                // what happens to a border that is not.
                                let local = crate::render::overlay_side(side, output_geometry)?;
                                Some((
                                    id,
                                    crate::render::rect_to_physical_edges(
                                        local,
                                        (0, 0).into(),
                                        scale,
                                    ),
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                // Where the window's own corner is, as opposed to where its
                // surface starts: the difference is the shadow a client draws
                // outside its geometry, and it is what a thumbnail has to be
                // scaled about.
                let origin =
                    crate::render::point_to_physical_i64(layout.loc, output_geometry.loc, scale);

                // Capture redaction follows the complete rendered footprint,
                // including client shadows and native popups. Merge the shell
                // frame too so a title beside private pixels is not retained.
                let private_x11_popup = window.x11_surface().and_then(|child| {
                    if view.is_some() || !child.is_override_redirect() {
                        return None;
                    }
                    // Resolved once and cached on the popup beside its
                    // redaction id, believed only while `views_stamp` still
                    // matches. This closure runs per override-redirect popup
                    // per output per frame, and the scan below costs Smithay's
                    // X11 surface-state mutex per candidate parent per lookup —
                    // while the answer only changes when the window list does,
                    // which is exactly what the stamp tracks: a cached answer
                    // survives every frame nothing was mapped, unmapped, or
                    // turned private, and is recomputed the frame something
                    // was. The popup's own transient-for and pid are read at
                    // resolution: they name the parent that was already there
                    // when the popup mapped.
                    let related = {
                        child
                            .user_data()
                            .insert_if_missing(|| X11PopupRelated(std::cell::Cell::new(None)));
                        let cached = child
                            .user_data()
                            .get::<X11PopupRelated>()
                            .expect("inserted above");
                        match cached.0.get() {
                            Some((at, related)) if at == views_stamp => related,
                            _ => {
                                let transient = child.is_transient_for();
                                let pid = child.pid();
                                let related = self.views.iter().any(|parent| {
                                    if parent.capture_allowed {
                                        return false;
                                    }
                                    let Some(parent) = parent.window.x11_surface() else {
                                        return false;
                                    };
                                    transient.is_some_and(|id| id == parent.window_id())
                                        || pid.is_some_and(|pid| parent.pid() == Some(pid))
                                        || (transient.is_none() && pid.is_none())
                                });
                                cached.0.set(Some((views_stamp, related)));
                                related
                            }
                        }
                    };
                    related.then(|| {
                        child.user_data().insert_if_missing(|| {
                            X11CaptureRedactionId(smithay::backend::renderer::element::Id::new())
                        });
                        child
                            .user_data()
                            .get::<X11CaptureRedactionId>()
                            .expect("inserted above")
                            .0
                            .clone()
                    })
                });
                let privacy = view
                    .filter(|view| !view.capture_allowed)
                    .map(|view| {
                        let window_scale = if view.scale.is_finite() && view.scale > 0.0 {
                            view.scale
                        } else {
                            1.0
                        };
                        (view.capture_redaction_id.clone(), window_scale, view.frame)
                    })
                    .or_else(|| private_x11_popup.map(|id| (id, 1.0, None)));
                let redaction = privacy.map(|(id, window_scale, frame)| {
                    let bbox = entry.space_bbox;
                    let has_popups = !entry.popups.is_empty();
                    let clip = (!has_popups).then_some(logical_clip).flatten();
                    (
                        id,
                        redaction_bounds(
                            bbox,
                            clip,
                            frame,
                            output_geometry,
                            origin,
                            scale,
                            window_scale,
                        ),
                    )
                });

                // The corner the shell drew, in physical pixels on this
                // output. Some windows have none: a fullscreen one, where the
                // stylesheet takes the border and the radius off and a rounded
                // video would be four notches of wallpaper in the corners of
                // the monitor, and a window smart radius has squared for the
                // same reason.
                let border = self.config.border.as_ref();
                // Square when the shell says so — smart radius, which is the
                // shell's call because only it knows the window is alone on
                // its workspace — or when the window is fullscreen, which the
                // stylesheet also draws without a border or a corner.
                let square = view.is_some_and(|view| view.square || view.wants_fullscreen());
                let radius = if square {
                    0
                } else {
                    border
                        .and_then(|border| border.radius)
                        .unwrap_or(crate::config::DEFAULT_BORDER_RADIUS)
                };
                // How much tighter the client's own corner is than the frame
                // around it. Configured, because the frame's thickness is.
                let width = border
                    .and_then(|border| border.width)
                    .unwrap_or(crate::config::DEFAULT_BORDER_WIDTH);
                let physical = |logical: i32| {
                    crate::render::clamp_f64_i32((f64::from(logical) * scale).round())
                };
                // The box the shell drew, before any thumbnail scale: the
                // element rounding it is wrapped by the one that shrinks it,
                // so a corner is described once at full size.
                let box_ =
                    crate::render::rect_to_physical_edges(layout, output_geometry.loc, scale);
                let rounded = (radius > width).then(|| (box_, physical(radius - width)));

                // The corners of that border, which the sides above do not
                // reach: the curve crosses into the hole, and inside the hole
                // the shell is behind whatever this window is floating over.
                // Only for a rounded window — a square one's border is the
                // four sides and nothing else.
                //
                // The wedges the border's curve occupies inside the hole, and
                // not the corner squares that hold them — see
                // `rounded::corner_wedges`, which computes and caches them and
                // holds why the two differ.
                let corners = view
                    .filter(|_| drawn_on_this_output && radius > width)
                    .and_then(|view| {
                        view.frame
                            .map(|frame| (frame, view.box_, view.scale, &view.corner_id))
                    })
                    .and_then(|(frame, hole, drawn_at, corner_id)| {
                        let hole = crate::render::drawn_hole_of(hole, drawn_at);
                        let hole = crate::render::overlay_side(hole, output_geometry)?;
                        let hole =
                            crate::render::rect_to_physical_edges(hole, (0, 0).into(), scale);
                        let frame = crate::render::overlay_side(frame, output_geometry)?;
                        let frame =
                            crate::render::rect_to_physical_edges(frame, (0, 0).into(), scale);
                        // Once per distinct geometry, not per frame: the
                        // inputs are constant for a window nobody is dragging,
                        // and this runs per floating rounded window per output
                        // per frame. The returned list is shared, so nothing
                        // downstream has to clone it.
                        let wedges = crate::rounded::corner_wedges(
                            hole,
                            physical(radius - width),
                            frame,
                            physical(radius),
                        );
                        (!wedges.is_empty()).then(|| (corner_id.clone(), wedges))
                    });

                // The outside of the same corner, for the border sides drawn
                // above the windows underneath a floating one.
                let overlay_rounded = (radius > 0 && !overlay.is_empty())
                    .then(|| {
                        view.and_then(|view| view.frame).map(|frame| {
                            let frame_rect = smithay::utils::Rectangle::<i32, Logical>::new(
                                (frame.x, frame.y).into(),
                                (frame.width, frame.height).into(),
                            );
                            (
                                crate::render::rect_to_physical_edges(
                                    frame_rect,
                                    output_geometry.loc,
                                    scale,
                                ),
                                physical(radius),
                            )
                        })
                    })
                    .flatten();

                Some(crate::render::WindowFrame {
                    window: window.clone(),
                    popups: entry.popups.clone(),
                    location,
                    origin,
                    clip,
                    rounded,
                    overlay_rounded,
                    // Both were stored and neither was ever applied: the
                    // overview drew its thumbnails and the compositor painted
                    // full-size windows into them, and a window faded out by
                    // the shell stayed solid.
                    scale: view
                        .map(|view| view.scale)
                        .filter(|s| s.is_finite() && *s > 0.0)
                        .unwrap_or(1.0),
                    // fadeDim eased it toward the target above. A view the map
                    // does not hold is drawn at its target — which is every
                    // view on a frame where no fade can be in flight.
                    opacity: view
                        .map(|view| match dim_opacities.get(&view.id) {
                            Some(eased) => *eased,
                            None => effective_opacity(
                                view.opacity,
                                view.rule_opacity,
                                view.id == focused,
                                view.wants_fullscreen(),
                                opacity_policy,
                            ),
                        })
                        .unwrap_or(1.0),
                    blur: view.map(|view| view.rule_blur).unwrap_or(false),
                    redaction,
                    overlay,
                    corners,
                })
            })
            .collect();

        // How many popups are about to be drawn, said when it changes. A menu
        // that is created, configured and then drawn zero times is a
        // different fault from one that is drawn somewhere unhelpful.
        //
        // Only when something is listening. The tally comes from the round's
        // own popup lists — the same ones `render::build` draws from — so
        // the census adds no tree walk of its own. Keyed by `output.name()`,
        // which allocates; skipped entirely at the default level.
        if tracing::enabled!(tracing::Level::DEBUG) {
            let popups: usize = windows.iter().map(|frame| frame.popups.len()).sum();
            // Per output: one monitor drawing a menu and the other not is the
            // ordinary case, and a single counter flapped between them once a
            // frame.
            let seen = self.popups_drawn.entry(output.name()).or_default();
            if popups != *seen {
                *seen = popups;
                tracing::debug!("popup: {popups} being drawn on {}", output.name());
            }
        }

        let (cursor, cursor_deadline) = self.cursor_for(output, output_geometry, scale);

        // Whichever backend painted it: a DMA-BUF, a rectangle in the layout
        // and a damage bag, which is all the element below needs. It does not
        // care whether WebKit handed the buffer over through an engine call or
        // a client attached it to a surface.
        //
        // Every page is placed by its own rectangle rather than at the layout's
        // origin. A desktop on its own spans the layout and the two are the
        // same; a `--url` page given one screen is not.
        let placed = |buffer: &smithay::backend::allocator::dmabuf::Dmabuf,
                      region: smithay::utils::Rectangle<i32, Logical>,
                      damage: smithay::backend::renderer::utils::DamageSnapshot<
            i32,
            smithay::utils::Buffer,
        >,
                      id: smithay::backend::renderer::element::Id| {
            crate::render::Shell {
                buffer: buffer.clone(),
                location: (
                    (i64::from(region.loc.x) - i64::from(output_geometry.loc.x)) as f64 * scale,
                    (i64::from(region.loc.y) - i64::from(output_geometry.loc.y)) as f64 * scale,
                )
                    .into(),
                damage,
                id,
            }
        };

        // Both backends' pages, in one pass: only one of them is ever running.
        // The desktop page is the one the overlays are cropped out of, so it is
        // the one that goes in `shell`; the rest are drawn beside it, under
        // everything, at their own corners.
        let mut shell = None;
        let mut pages = Vec::new();
        let mut place_page = |desktop: bool, element: crate::render::Shell| {
            if desktop && shell.is_none() {
                shell = Some(element);
            } else {
                pages.push(element);
            }
        };
        #[cfg(feature = "wpe")]
        for page in &self.shells {
            if let Some((buffer, _)) = page.owned.as_ref() {
                place_page(
                    page.desktop,
                    placed(
                        buffer,
                        page.region,
                        page.damage.snapshot(),
                        page.element_id.clone(),
                    ),
                );
            }
        }
        for page in &self.shell_clients {
            if let Some((buffer, _)) = page.owned.as_ref() {
                place_page(
                    page.desktop,
                    placed(
                        buffer,
                        page.region,
                        page.damage.snapshot(),
                        page.element_id.clone(),
                    ),
                );
            }
        }

        // Whether the desktop page's rectangle covers this whole screen, for
        // the lock screen alone. Every other use of the shell's buffer is
        // happy to cover part of a monitor and leave the rest to the clear
        // colour; a lock screen is not, because the part it does not cover is
        // the part the desktop would show through.
        let shell_covers_output = self.shell_clients.iter().any(|page| {
            page.desktop && page.owned.is_some() && page.region.contains_rect(output_geometry)
        }) || {
            #[cfg(feature = "wpe")]
            {
                self.shells.iter().any(|page| {
                    page.desktop
                        && page.owned.is_some()
                        && page.region.contains_rect(output_geometry)
                })
            }
            #[cfg(not(feature = "wpe"))]
            {
                false
            }
        };

        // This monitor's wallpaper terminal, at this monitor's own origin.
        //
        // Not placed like the shell, which is one buffer across the layout and
        // is offset by where the output starts in it. There is a terminal per
        // screen, each configured to that screen's size, so each one begins at
        // the corner of the screen it belongs to.
        //
        // `alive` like every other walk over a client surface: the destroy
        // handler drops the terminal's toplevel as it goes, but that is
        // bookkeeping — this is the direct check, and a dead `WlSurface`
        // handed to the renderer's surface-tree walk panics in Smithay rather
        // than drawing nothing.
        let background = self
            .background_surface_for(output)
            .filter(|surface| smithay::utils::IsAlive::alive(*surface))
            .cloned()
            .map(|surface| (surface, Point::from((0, 0))));

        // The part of the shell that goes above the windows, in this output's
        // own physical coordinates.
        let visible = smithay::utils::Rectangle::<i32, Logical>::from_size(
            (output_geometry.size.w, output_geometry.size.h).into(),
        );
        let commit = self.shell_overlays.commit();
        let overlay: Vec<_> = self
            .shell_overlays
            .slots()
            .iter()
            .filter_map(|slot| {
                let local = smithay::utils::Rectangle::<i32, Logical>::new(
                    (
                        crate::render::clamp_i32(
                            i64::from(slot.rect.loc.x) - i64::from(output_geometry.loc.x),
                        ),
                        crate::render::clamp_i32(
                            i64::from(slot.rect.loc.y) - i64::from(output_geometry.loc.y),
                        ),
                    )
                        .into(),
                    slot.rect.size,
                );
                // Nothing of it on this monitor: a notification is drawn on one
                // of them and the others carry on as they were.
                let clipped = local.intersection(visible)?;
                // The blur gets its own id, not the overlay's. The damage
                // tracker keys `needs_capture` on the id, and an effect sharing
                // one with the texture drawn over it makes the tracker ask the
                // texture to capture the framebuffer — which a texture element
                // cannot do. See `ShellOverlays`.
                let blur = slot.blur_id.clone().map(|blur_id| (blur_id, commit));
                Some((
                    slot.id.clone(),
                    crate::render::rect_to_physical_edges(clipped, (0, 0).into(), scale),
                    blur,
                ))
            })
            .collect();

        // Closing windows fading over their last frame, on this output only.
        // Sampled from the ghosts the presented round is keeping — expiry
        // happened once in `advance_fades`, before any output was built, so
        // this only projects the survivors onto this output. A ghost still
        // drawing, or a close still queued for the snapshot this frame's pass
        // is about to take, owes the next frame a step as much as a dim ease
        // does — and on a still desk nothing else will ask for it.
        let ghosts = self.ghosts_for(output_geometry, scale);
        if !ghosts.is_empty() || self.fade_in_flight() {
            fade_in_flight = true;
        }

        // fadePopups: the alphas sampled once for this presented round by
        // `advance_fades` — see `fade_snapshot`. A popup not listed is fully
        // drawn, which is also the answer before the first presented round.
        let popup_alphas = std::sync::Arc::clone(&self.fade_snapshot.popups);

        crate::render::Frame {
            layers_above,
            windows,
            ghosts,
            popup_alphas,
            layers_below,
            shell,
            pages,
            background,
            overlay,
            cursor,
            cursor_deadline,
            fade_in_flight,
            // The magnified region, on the output the pointer is on and no
            // other. `output_geometry` rather than the output's own mode: the
            // magnifier works in the layout's logical coordinates, which is
            // what the pointer is in and what the hit test is in, and being
            // in the same space as those is the whole reason nothing else has
            // to be told about it.
            magnify: self.magnified_view(output_geometry),
            output_geometry,
            scale,
            // Nothing is locked on nearly every frame this compositor ever
            // draws, and `output.name()` allocates a `String` to ask — so the
            // empty map is answered without building the key for it.
            lock: (!self.lock_surfaces.is_empty())
                .then(|| self.lock_surfaces.get(&output.name()))
                .flatten()
                // A locker that exited leaves its surfaces behind until the
                // next housekeeping tick; drawing one is drawing nothing.
                .filter(|lock| smithay::utils::IsAlive::alive(lock.wl_surface()))
                .map(|lock| lock.wl_surface().clone()),
            // Black while locked with nothing drawing, and black while the
            // outputs are blanked — the lock delay's black phase is a blank
            // (`arm_lock_delay` stands the screens down before the lock
            // lands), so a frame built in that window is black on every
            // backend, not only where DPMS can turn a panel off. Without
            // the blanked half a headless or nested frame — and every
            // capture composited from one — hands back the desktop the
            // person is being shown nothing of.
            locked_blank: self.locked || self.idle.blanked(),
            // Drawn only where all three hold: the session is locked with the
            // built-in screen, the shell has drawn one for *this* lock and
            // painted since saying so, and its rectangle covers this monitor.
            // Anything short of all three is a black screen, which is the side
            // to fail on.
            shell_lock: self.locked
                && self.lock_owned_by_shell
                && shell_covers_output
                && self.lock_screen_is_drawing(),
        }
    }

    /// The pointer image for an output, resolved but not imported.
    ///
    /// The second half is the deadline for the frame after this one when the
    /// image is animated: resolved here because this is where the theme's
    /// timeline is read, but returned rather than armed, because building a
    /// frame is not presenting it — a screencopy builds the same frame.
    fn cursor_for(
        &mut self,
        output: &Output,
        output_geometry: Rectangle<i32, Logical>,
        scale: f64,
    ) -> (crate::render::Cursor, Option<std::time::Duration>) {
        use smithay::input::pointer::CursorImageStatus;

        // Still for long enough that the deadline took it away. Before the
        // client's own image is looked at, because the setting is about the
        // pointer being on the screen at all — a text field's I-beam parked
        // over a film is the same thing it is there to remove.
        if self.cursor_hide.hidden() {
            return (crate::render::Cursor::Hidden, None);
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return (crate::render::Cursor::Hidden, None);
        };
        let at = pointer.current_location();
        if !output_geometry.to_f64().contains(at) {
            return (crate::render::Cursor::Hidden, None);
        }
        let local = (at - output_geometry.loc.to_f64()).to_physical(scale);

        let status = live_cursor_image(crate::cursor::active_image(
            self.tablet_cursor_status.as_ref(),
            &self.cursor_status,
        ));

        match status {
            CursorImageStatus::Hidden => (crate::render::Cursor::Hidden, None),
            CursorImageStatus::Surface(surface) => {
                let hotspot = smithay::wayland::compositor::with_states(&surface, |states| {
                    states
                        .data_map
                        .get::<std::sync::Mutex<smithay::input::pointer::CursorImageAttributes>>()
                        // Read, not obeyed: a panic in whichever client thread
                        // held this last says nothing about the hotspot, and
                        // this runs every frame — a poisoned lock here would be
                        // a permanent cursor, not a diagnosis.
                        .map(|attrs| attrs.lock().unwrap_or_else(|e| e.into_inner()).hotspot)
                        .unwrap_or_default()
                });
                // The surface is drawn at the pointer minus its hotspot, and
                // `build` subtracts the hotspot — so this carries the pointer
                // position folded in.
                let at = local.to_i32_round();
                let offset = cursor_surface_offset(hotspot, scale, at);
                (crate::render::Cursor::Surface(surface, offset), None)
            }
            CursorImageStatus::Named(shape) => {
                let millis = self.start_time.elapsed().as_millis() as u64;
                match self.cursor_theme.image(
                    shape.name(),
                    // The same key `preload` loaded this shape under; a
                    // different rounding here is a permanent miss.
                    crate::cursor::render_scale(scale),
                    millis,
                ) {
                    Some(step) => {
                        // The frame that replaces this one is asked for by
                        // whoever presents it, from the deadline handed back
                        // here — building a frame is not presenting it, and a
                        // screencopy builds the same one. A themed cursor is
                        // the only thing on the desktop that changes with
                        // nothing behind it — a spinner has no client
                        // committing and no damage to draw it — so the
                        // compositor has to be the one keeping time. Nothing is
                        // due for a still cursor, or for one that is about to
                        // be hidden.
                        //
                        // The wait is clamped here rather than at the arming
                        // call because this is the one place that knows which
                        // head the image was resolved for: `frame_interval_of`
                        // is that output's own period, and the desk-wide
                        // `frame_interval` an arming backend would have to ask
                        // is the *fastest* output's — a 240 Hz panel beside a
                        // 60 Hz one had the 60 Hz screen's spinner built four
                        // times for every frame it could show.
                        let own = self.frame_interval_of(output);
                        let deadline = step.next.map(|next| next.max(own));
                        let image = step.image;
                        let at: Point<i32, Physical> = local.to_i32_round();
                        let at = Point::from((
                            at.x.saturating_sub(image.hotspot.x),
                            at.y.saturating_sub(image.hotspot.y),
                        ));
                        (
                            crate::render::Cursor::Image(image, at),
                            // The deadline the presenting backend arms, in this
                            // output's own periods.
                            deadline,
                        )
                    }
                    None => {
                        if !self.cursor_warned {
                            self.cursor_warned = true;
                            tracing::warn!(
                                "no xcursor image for {:?}; set XCURSOR_THEME to a theme that is installed",
                                shape.name()
                            );
                        }
                        (crate::render::Cursor::Hidden, None)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    #[test]
    fn opacity_inputs_compose_and_clamp_once() {
        let policy = viewport_ipc::event::Opacity {
            active: 0.9,
            inactive: 0.5,
            fullscreen: 0.8,
        };
        let close = |actual: f32, expected: f32| {
            assert!((actual - expected).abs() < f32::EPSILON * 4.0);
        };
        close(
            effective_opacity(0.8, 0.5, true, false, Some(&policy)),
            0.36,
        );
        close(
            effective_opacity(0.8, 0.5, false, false, Some(&policy)),
            0.2,
        );
        close(
            effective_opacity(0.8, 0.5, false, true, Some(&policy)),
            0.32,
        );
        close(effective_opacity(0.8, 0.5, true, true, Some(&policy)), 0.32);
        assert_eq!(effective_opacity(0.8, 2.0, true, false, Some(&policy)), 1.0);
        close(effective_opacity(0.8, 0.5, false, false, None), 0.4);
    }

    #[test]
    fn a_dead_cursor_surface_falls_back_to_the_default_cursor() {
        use smithay::input::pointer::CursorImageStatus;
        use smithay::reexports::wayland_server::backend::ObjectId;
        use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
        use smithay::reexports::wayland_server::{Display, Resource as _};

        // A handle that names no object at all. Its user data is absent, so
        // `IsAlive::alive` itself cannot be asked — which is why the decision
        // takes the answer as an argument; the production caller passes
        // Smithay's.
        let display = Display::<()>::new().expect("a Wayland display");
        let surface = WlSurface::from_id(&display.handle(), ObjectId::null())
            .expect("a null wl_surface handle");

        let status = live_cursor_image_when(CursorImageStatus::Surface(surface.clone()), |_| false);
        assert!(matches!(status, CursorImageStatus::Named(_)));

        // A live surface is left exactly as it was.
        let status = live_cursor_image_when(CursorImageStatus::Surface(surface), |_| true);
        assert!(matches!(status, CursorImageStatus::Surface(_)));
    }

    #[test]
    fn an_extreme_cursor_hotspot_saturates_instead_of_overflowing() {
        let offset = cursor_surface_offset(
            Point::<i32, Logical>::from((i32::MIN, i32::MAX)),
            1.0,
            Point::<i32, Physical>::from((0, 0)),
        );
        assert_eq!(offset, Point::<i32, Physical>::from((i32::MIN, i32::MAX)));

        let offset = cursor_surface_offset(
            Point::<i32, Logical>::from((0, 0)),
            1.0,
            Point::<i32, Physical>::from((i32::MAX, i32::MIN)),
        );
        assert_eq!(offset, Point::<i32, Physical>::from((-i32::MAX, i32::MAX)));
    }

    #[test]
    fn layer_capture_bounds_follow_the_render_origin_and_include_popups() {
        let location = Point::<i32, Physical>::from((8, 12));
        // At 1.2, combining logical coordinates first would round the left
        // edge to 5. Rendering rounds the origin and negative offset
        // separately and starts at 4, which redaction must cover.
        let tree = Rectangle::<i32, Logical>::new((-3, 0).into(), (360, 90).into());

        assert_eq!(
            placed_layer_bounds(location, tree, 1.2),
            Rectangle::<i32, Physical>::new((3, 11).into(), (435, 110).into())
        );

        let separately_rounded = Rectangle::<i32, Logical>::new((1, 0).into(), (1, 1).into());
        assert_eq!(
            placed_layer_bounds((0, 0).into(), separately_rounded, 1.5),
            Rectangle::<i32, Physical>::new((0, -1).into(), (4, 4).into())
        );

        assert!(
            placed_layer_bounds((100, 100).into(), Rectangle::<i32, Logical>::default(), 1.5,)
                .is_empty()
        );
    }

    /// The popup-relation cache is believed while the stamp matches, so every
    /// event that could change the answer has to move the stamp — and does:
    /// inserts mint an id above every id before them, removes shrink the
    /// count, and a capture-policy flip moves the private count. The one
    /// remove with one insert beside it is the case where only the id moves,
    /// and it moves.
    #[test]
    fn any_change_to_the_window_list_moves_the_view_stamp() {
        let before = ViewStamp::of([(1, true), (2, true)].into_iter());
        assert_eq!(
            before,
            ViewStamp::of([(1, true), (2, true)].into_iter()),
            "the same list stamps the same"
        );
        assert_ne!(
            before,
            ViewStamp::of([(1, true), (2, true), (3, true)].into_iter()),
            "an insert moves the highest id"
        );
        assert_ne!(
            before,
            ViewStamp::of([(1, true)].into_iter()),
            "a remove moves the count"
        );
        assert_ne!(
            before,
            ViewStamp::of([(1, true), (2, false)].into_iter()),
            "a capture-policy flip moves the private count"
        );
        assert_ne!(
            ViewStamp::of([(1, false), (2, true)].into_iter()),
            ViewStamp::of([(1, true), (2, false)].into_iter()),
            "swapping which view is private moves the private fingerprint even at constant count"
        );
        assert_ne!(
            before,
            ViewStamp::of([(1, true), (3, true)].into_iter()),
            "removed one and inserted one in its place: only the id moves, and it does"
        );
    }

    #[test]
    fn redaction_bounds_survives_wire_floor_subsurface_on_offset_monitor() {
        let output = Rectangle::<i32, Logical>::new((100, 50).into(), (1920, 1080).into());
        // A hostile subsurface at i32::MIN spanning back into the window at x=200.
        let bbox = Rectangle::<i32, Logical>::new((i32::MIN, 60).into(), (i32::MAX, 200).into());
        let frame = Some(viewport_ipc::geometry::Box {
            x: 190,
            y: 55,
            width: 320,
            height: 220,
        });
        let redacted = redaction_bounds(bbox, None, frame, output, (100, 10).into(), 1.0, 1.0);
        // Must not panic or wrap; covers from output left edge (0) across the frame (410).
        assert_eq!(
            redacted,
            Rectangle::<i32, Physical>::new((0, 5).into(), (410, 220).into())
        );

        // Ordinary thumbnail scaling shrinks about `origin`.
        let normal = Rectangle::<i32, Logical>::new((200, 150).into(), (400, 200).into());
        let scaled = redaction_bounds(normal, None, None, output, (100, 100).into(), 1.0, 0.5);
        assert_eq!(
            scaled,
            Rectangle::<i32, Physical>::new((100, 100).into(), (200, 100).into())
        );

        // An unmapped or zero-size layer surface has an empty tree and must
        // not produce a padded 2x2 redaction rectangle.
        let empty = placed_layer_bounds((50, 50).into(), Rectangle::default(), 2.0);
        assert!(empty.is_empty());
    }

    #[test]
    fn effective_opacity_rejects_nan_infinity_and_f32_overflow() {
        let huge_policy = viewport_ipc::event::Opacity {
            active: 1e40,
            inactive: f64::NAN,
            fullscreen: f64::INFINITY,
        };
        let zero_times_huge = effective_opacity(0.0, 1.0, true, false, Some(&huge_policy));
        assert_eq!(zero_times_huge, 0.0);
        assert!(zero_times_huge.is_finite());

        let nan_base = effective_opacity(f32::NAN, f32::INFINITY, false, false, Some(&huge_policy));
        assert!(nan_base.is_finite() && (0.0..=1.0).contains(&nan_base));

        let fs_inf = effective_opacity(0.5, 2.0, false, true, Some(&huge_policy));
        assert_eq!(fs_inf, 1.0);

        // NaN, infinity, and negative policy values must fall back to 1.0,
        // not clamp NaN to f32::MAX via f64::min.
        assert_eq!(
            effective_opacity(0.5, 1.0, false, false, Some(&huge_policy)),
            0.5
        );
        assert_eq!(
            effective_opacity(0.5, 1.0, false, true, Some(&huge_policy)),
            0.5
        );
        let neg_policy = viewport_ipc::event::Opacity {
            active: -0.25,
            inactive: f64::NEG_INFINITY,
            fullscreen: f64::NAN,
        };
        assert_eq!(
            effective_opacity(0.5, 1.0, true, false, Some(&neg_policy)),
            0.5
        );
        assert_eq!(
            effective_opacity(0.5, 1.0, false, false, Some(&neg_policy)),
            0.5
        );
        assert_eq!(
            effective_opacity(0.5, 1.0, false, true, Some(&neg_policy)),
            0.5
        );
    }

    #[test]
    fn redaction_bounds_rejects_non_finite_or_non_positive_scale() {
        let output = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 1080).into());
        let bbox = Rectangle::<i32, Logical>::new((100, 150).into(), (400, 200).into());
        for bad_scale in [f64::INFINITY, f64::NAN, -1.0, 0.0] {
            let bounds =
                redaction_bounds(bbox, None, None, output, (100, 150).into(), 1.0, bad_scale);
            assert_eq!(
                bounds,
                Rectangle::<i32, Physical>::new((100, 150).into(), (400, 200).into()),
                "non-finite or non-positive window_scale ({bad_scale}) must never drop redaction"
            );
        }

        // Huge finite window_scale must expand to output bounds without wrapping or emptying.
        let blown_up = redaction_bounds(bbox, None, None, output, (200, 200).into(), 1.0, 1e308);
        assert_eq!(
            blown_up,
            Rectangle::<i32, Physical>::new((0, 0).into(), (1920, 1080).into())
        );
    }

    /// A menu hanging past its window and over the seam is on both outputs'
    /// frames. Filtering by the toplevel's own geometry kept it on the output
    /// the window sits on and cut the overhang off at that screen's edge.
    #[test]
    fn a_popup_over_the_seam_reaches_the_output_beside_it() {
        let left = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::<i32, Logical>::new((1920, 0).into(), (1920, 1080).into());
        // A window wholly on the left output: 600 wide at x = 1200.
        let layout = Rectangle::<i32, Logical>::new((1200, 100).into(), (600, 500).into());
        let origin = (0, 0).into();
        let window_only = Rectangle::<i32, Logical>::new((0, 0).into(), (600, 500).into());
        assert!(footprint_reaches_output(window_only, origin, layout, left));
        assert!(
            !footprint_reaches_output(window_only, origin, layout, right),
            "a window that stops short of the seam is not on the output past it"
        );

        // The same window with a menu opening 700 px past its right edge. The
        // footprint crosses, so the right output has to draw its share of it
        // rather than cropping the menu at the seam.
        let with_menu = Rectangle::<i32, Logical>::new((0, 0).into(), (1300, 500).into());
        assert!(
            footprint_reaches_output(with_menu, origin, layout, right),
            "the overhang past the seam is on the right output and cannot be cut there"
        );
        // And it is still on the left one, which keeps its half.
        assert!(footprint_reaches_output(with_menu, origin, layout, left));
    }

    /// The footprint is shifted into space coordinates in `i64`. A surface
    /// origin and a layout at opposite ends of a wide logical space would wrap
    /// an `i32` sum onto an output the popup never reaches.
    #[test]
    fn a_popup_at_the_far_end_of_the_layout_does_not_wrap_onto_an_output() {
        let output = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 1080).into());
        let footprint = Rectangle::<i32, Logical>::new((i32::MIN, 0).into(), (8, 8).into());
        let layout = Rectangle::<i32, Logical>::new((-(1 << 30), 0).into(), (8, 8).into());
        // dx = -2^30 - 2^30 = -2^31, so `i32::MIN + dx` is -2^32 and would
        // wrap to exactly 0 — the output's left edge — in `i32`.
        assert!(
            !footprint_reaches_output(footprint, (1 << 30, 0).into(), layout, output),
            "a popup 2^32 left of the output must not wrap onto it"
        );
    }

    /// Fade and ghost state is global and time-based: it must be advanced
    /// once per presented round, not once per `frame_for` build.
    ///
    /// `frame_for` runs per output and for every screencopy/portal build, so
    /// advancing there sampled `Instant::now()` N times per round, pruned
    /// against one output (restarting other heads' popup fades), and set the
    /// global `needs_render` from a capture build — turning one head's fade
    /// into an all-output recomposite. The snapshot taken by
    /// `advance_fades` is what every build in the round reads instead, and
    /// only the presented round dirties (scoped, via `mark_output_dirty`).
    ///
    /// A `ViewportState` cannot be built in a unit test, so — like the cursor
    /// deadline invariant in `cursor.rs` — this is checked against the sources.
    #[test]
    fn fade_and_ghost_state_advances_once_per_presented_frame_not_per_build() {
        let source = include_str!("render_frame.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        let start = source
            .find("pub fn frame_for(")
            .expect("frame_for in the source");
        let rest = &source[start..];
        let frame_for = &rest[..rest
            .find("\n    /// The pointer image")
            .expect("cursor_for")];

        assert!(
            !frame_for.contains("animated_dim_opacity"),
            "frame_for must not advance fadeDim — it runs per output and per capture"
        );
        assert!(
            !frame_for.contains("popup_fade_alpha"),
            "frame_for must not advance fadePopups — it runs per output and per capture"
        );
        assert!(
            !frame_for.contains("expire_ghosts"),
            "frame_for must not expire ghosts — ghosts_for sampling does that, once per round"
        );
        assert!(
            !frame_for.contains("self.needs_render"),
            "building a frame must not set the global render flag — \
             a screencopy build sets it and recomposites the desk"
        );
        assert!(
            frame_for.contains("fade_snapshot"),
            "frame_for must read the snapshot the presented round took"
        );

        // The one place that advances: once per round, pruning against the
        // whole desk, and dirtying only the outputs a fade is visible on.
        let advance = source
            .find("fn advance_fades(")
            .expect("advance_fades in the source");
        let rest = &source[advance..];
        let advance = &rest[..rest.find("\n    pub fn frame_for(").expect("frame_for")];
        assert!(advance.contains("animated_dim_opacity"));
        assert!(advance.contains("popup_fade_alpha"));
        assert!(advance.contains("expire_ghosts"));
        assert!(
            !advance.contains("self.needs_render"),
            "advancing fades must dirty scoped outputs, never the global flag"
        );
        assert!(
            advance.contains("mark_output_dirty"),
            "an in-flight fade dirties only the outputs it is drawn on"
        );

        // And the presentation entry points are where it is taken: the DRM
        // render round, the nested redraw, and the headless tick. Capture
        // builds never take it.
        let clock = include_str!("frame_clock.rs");
        let clock = clock.split("#[cfg(test)]").next().unwrap_or(clock);
        let start = clock
            .find("pub fn render_if_needed(")
            .expect("render_if_needed");
        let rest = &clock[start..];
        let render_if_needed = &rest[..rest.find("\n    /// Send unthrottled").expect("the end")];
        assert!(
            render_if_needed.contains("advance_fades()"),
            "the presented round must snapshot fades before building any output"
        );
        assert!(
            !include_str!("capture.rs").contains("advance_fades()"),
            "a capture build must not advance the desktop's fades"
        );
        assert!(
            include_str!("../udev.rs").contains("advance_fades()"),
            "the DRM presented round (render / vblank) must snapshot fades"
        );
        assert!(
            include_str!("../winit.rs").contains("advance_fades()"),
            "the nested presented redraw must snapshot fades"
        );
        assert!(
            include_str!("../headless.rs").contains("advance_fades()"),
            "the headless tick must snapshot fades before servicing captures"
        );
    }

    #[test]
    fn advance_fades_merges_popup_loop_and_frame_for_skips_drawn_vec() {
        let source = include_str!("render_frame.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let snapshot_at = source
            .find("fn round_window_snapshot(")
            .expect("round_window_snapshot");
        let advance_at = source.find("fn advance_fades(").expect("advance_fades");
        let frame_for_at = source.find("pub fn frame_for(").expect("frame_for");
        let snapshot = &source[snapshot_at..advance_at];
        let advance = &source[advance_at..frame_for_at];
        let cursor_for_at = source[frame_for_at..]
            .find("fn cursor_for(")
            .expect("cursor_for");
        let frame_for = &source[frame_for_at..frame_for_at + cursor_for_at];

        assert!(
            !advance.contains("let outputs: Vec<Output>"),
            "advance_fades must not eagerly collect outputs into a Vec"
        );
        assert_eq!(
            snapshot.matches("PopupManager::popups_for_surface").count(),
            1,
            "the round snapshot must walk a window's popups once"
        );
        assert!(
            !advance.contains("PopupManager::popups_for_surface"),
            "advance_fades reads the round snapshot's popups instead of re-walking them"
        );
        assert!(
            !frame_for.contains("let mut drawn:"),
            "frame_for must populate shell/pages without an intermediate drawn Vec"
        );
        assert!(
            frame_for.contains("std::sync::Arc::clone(&self.fade_snapshot.popups)"),
            "frame_for must share popup_alphas as an Arc"
        );
    }

    /// The presented round takes its fade snapshot once, and the per-crtc
    /// renders of that round do not advance the fades a second time.
    ///
    /// `render_if_needed` drives every crtc through `render_presented`, which
    /// never advances; the public `render` (a vblank, recovery, resume) is
    /// the standalone path and advances once. A two-monitor DRM round used to
    /// call `advance_fades` three times — once in `render_if_needed` and once
    /// in each `udev::render` — sampling different instants per head and
    /// rebuilding the snapshot map for nothing.
    #[test]
    fn the_presented_round_advances_fades_once_and_each_crtc_reads_the_snapshot() {
        let clock = include_str!("frame_clock.rs");
        let clock = clock.split("#[cfg(test)]").next().unwrap_or(clock);
        let start = clock
            .find("pub fn render_if_needed(")
            .expect("render_if_needed");
        let rest = &clock[start..];
        let render_if_needed = &rest[..rest
            .find("\n    /// Send unthrottled")
            .expect("the end of render_if_needed")];
        assert_eq!(
            render_if_needed.matches("self.advance_fades();").count(),
            1,
            "render_if_needed takes the round's fade snapshot exactly once"
        );
        assert!(
            render_if_needed.contains("self.render_presented(crtc)"),
            "every crtc of the round is drawn from the snapshot the round took"
        );
        assert!(
            !render_if_needed.contains("self.render(crtc)"),
            "render_if_needed must not call the standalone render that would advance again"
        );
        assert!(
            render_if_needed.contains("self.udev.as_ref().map("),
            "the round only presents where there are DRM crtcs"
        );

        let udev = include_str!("../udev.rs");
        let udev = udev.split("#[cfg(test)]").next().unwrap_or(udev);
        let start = udev
            .find("pub fn render(&mut self, id: OutputId)")
            .expect("the standalone render");
        let render = &udev[start..];
        let render = &render[..render.find("\n    /// Draw one output whose").expect("end")];
        assert!(
            render.contains("self.render_output(id, true)"),
            "the standalone render advances exactly once through render_output"
        );
        let start = udev
            .find("pub(crate) fn render_presented(&mut self, id: OutputId)")
            .expect("render_presented");
        let presented = &udev[start..];
        let presented = &presented[..presented.find("\n    /// Draw one output,").expect("end")];
        assert!(
            presented.contains("self.render_output(id, false)"),
            "render_presented draws without advancing the fades"
        );
        assert!(
            !presented.contains("advance_fades"),
            "a per-crtc render of a round must not advance fades"
        );
        let start = udev
            .find("fn render_output(&mut self, id: OutputId, advance_fades: bool)")
            .expect("render_output");
        let body = &udev[start..];
        let body = &body[..body
            .find("let frame = self.frame_for(")
            .unwrap_or(body.len())];
        assert!(
            body.contains("if advance_fades {") && body.contains("self.advance_fades();"),
            "render_output advances only for a standalone present"
        );
    }

    /// The window/popup snapshot is resolved once for the round, not per
    /// output, and `frame_for` reads it instead of re-walking the Space and
    /// every window's popup tree for every monitor.
    #[test]
    fn the_round_snapshot_resolves_windows_once_for_every_output() {
        let source = include_str!("render_frame.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let snapshot_at = source
            .find("fn round_window_snapshot(")
            .expect("round_window_snapshot");
        let advance_at = source.find("fn advance_fades(").expect("advance_fades");
        let frame_for_at = source.find("pub fn frame_for(").expect("frame_for");
        let cursor_at = source[frame_for_at..]
            .find("fn cursor_for(")
            .expect("cursor_for");
        let snapshot = &source[snapshot_at..advance_at];
        let advance = &source[advance_at..frame_for_at];
        let frame_for = &source[frame_for_at..frame_for_at + cursor_at];

        for needle in [
            "self.space.elements().rev()",
            "self.space.element_geometry(",
            "PopupManager::popups_for_surface(",
            "bbox_from_surface_tree(",
            "crate::fade::RoundWindow {",
        ] {
            assert!(
                snapshot.contains(needle),
                "round_window_snapshot must resolve {needle} once for the round"
            );
        }
        assert!(
            advance.contains("let round_windows = self.round_window_snapshot();"),
            "advance_fades must take the round snapshot before any frame or fade walk"
        );
        assert!(
            advance.contains("windows: round_windows"),
            "the round snapshot must be stored on the FadeSnapshot every build reads"
        );
        assert!(
            !frame_for.contains("self.space.elements()")
                && !frame_for.contains("element_geometry(")
                && !frame_for.contains("window.bbox_with_popups")
                && !frame_for.contains("element_bbox(")
                && !frame_for.contains("popups_for_surface"),
            "frame_for must read the round snapshot instead of per-output Space/popup walks"
        );
        assert!(
            frame_for.contains(".fade_snapshot\n            .windows"),
            "frame_for walks the snapshot's windows"
        );
        assert!(
            frame_for.contains("popups: entry.popups.clone()"),
            "the window's popups ride the WindowFrame into render::build"
        );

        let render = include_str!("../render.rs");
        let render = render.split("#[cfg(test)]").next().unwrap_or(render);
        let layers_at = render.find("fn layers<R>(").expect("layers");
        let window_loop = render[layers_at..]
            .find("for WindowFrame {")
            .expect("the window loop");
        let body = &render[layers_at + window_loop..];
        let body = &body[..body.find("\nfn push_layer<R>").expect("the end of layers")];
        assert!(
            !body.contains("PopupManager::popups_for_surface"),
            "render::build must draw the snapshot's popups, not walk the popup tree per output"
        );
        assert!(
            body.contains("for (popup, offset) in popups"),
            "render::build reads the popup list from the WindowFrame"
        );
    }

    /// The default 200ms motion must not defeat the fade-walk skips, and the
    /// dim snapshot must only carry entries that actually differ from their
    /// target — a missing key is drawn at its target by `frame_for`.
    #[test]
    fn the_default_motion_skips_idle_fade_walks_and_identity_dim_entries() {
        let source = include_str!("render_frame.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let advance_at = source.find("fn advance_fades(").expect("advance_fades");
        let frame_for_at = source.find("pub fn frame_for(").expect("frame_for");
        let advance = &source[advance_at..frame_for_at];

        assert!(
            advance.contains("if self.fades.dim_needs_walk(motion) {"),
            "the fadeDim walk must be gated on a fade actually being tracked"
        );
        assert_eq!(
            advance.matches("dim.insert(").count(),
            1,
            "the only dim insert is the guarded one"
        );
        assert!(
            advance.contains("if (opacity - target).abs() > f32::EPSILON {")
                && advance.contains("dim.insert(view.id, opacity);"),
            "only a dim value that differs from its target may be inserted"
        );
        assert!(
            advance.contains("self.fades.popups_need_walk(motion, popup_now)"),
            "the fadePopups walk must be gated on popup activity or an in-flight fade"
        );
        assert!(
            advance.contains("self.fades.take_popup_dirty();"),
            "the popup-commit notice is consumed once the walk has looked"
        );
        assert!(
            advance.contains("for window in &round_windows {")
                && advance.contains("for (popup, _) in &window.popups {"),
            "the popup fade walk reads the round snapshot's popup lists"
        );
        let compositor = include_str!("../handlers/compositor.rs");
        assert!(
            compositor.contains("state.note_popup_commit(surface);"),
            "the compositor's pre-commit hook must notice popup commits"
        );
    }
}
