// SPDX-License-Identifier: GPL-3.0-or-later
//
// The compositor's half of windowsOut: deciding a close is worth fading,
// photographing the closing window while a renderer is in hand, and keeping
// the resulting ghosts until their fade is spent.

use super::*;

/// How many closing windows one pass photographs.
///
/// A snapshot is an offscreen composite plus a full-window readback, so a
/// frame that closed many windows at once would otherwise pay for every one of
/// them in the same pass. Past this, the rest wait for the next frame (and are
/// dropped by `expire_ghosts` once their motion has run out).
const SNAPSHOTS_PER_PASS: usize = 2;

/// Whether a `windowsOut` fade can be seen at all.
///
/// A locked session draws nothing through the lock; a blanked screen draws
/// nothing whatever, and no frame will run to photograph a close or to sample
/// a fade while it is off; and motion off (a zero duration) is the instant
/// removal it asks for.
fn fade_visible(locked: bool, blanked: bool, motion: crate::ghost::GhostMotion) -> bool {
    !locked && !blanked && !motion.duration.is_zero()
}

/// Detached snapshot metadata for a closed view awaiting its `windowsOut`
/// photograph. Keeping the handle here rather than in `views` and `space`
/// guarantees a closed window is unreachable by IPC, hit-testing, and frame
/// building as soon as it closes.
#[derive(Clone)]
pub struct ClosingView {
    pub id: u32,
    pub window: smithay::desktop::Window,
    pub box_: viewport_ipc::geometry::Box,
    pub capture_allowed: bool,
    pub queued_at: std::time::Instant,
    /// The pixel bytes this entry will pin once photographed: the box at
    /// four bytes a pixel (`crate::ghost::closing_box_bytes`), which is
    /// what `Ghost::bytes` counts for the kept frame. The queue is bounded
    /// by the same count and byte budget as the ghosts it feeds (see
    /// `trim_closing_views`), and this is the figure that budget reads —
    /// the queue holds `Window` clones pinning dead surfaces and their
    /// buffers, so an unbounded queue is unbounded memory held open by
    /// closes nobody has photographed yet.
    pub bytes: usize,
}

impl ViewportState {
    /// The close motion the config asks for, resolved through the windowsOut
    /// leaf's inheritance.
    pub(crate) fn ghost_motion(&self) -> crate::ghost::GhostMotion {
        crate::ghost::resolve_motion(self.config.motion.as_ref())
    }

    /// Whether a closing view should be photographed and faded rather than
    /// removed at once. A window nobody can see — minimized, hidden, never
    /// mapped, or one whose rule forbids capture — has no frame worth keeping;
    /// a locked session draws nothing through the lock; a blanked screen draws
    /// nothing and never reaches the pass that photographs the close, so
    /// queueing one there holds its window and buffers until the screen comes
    /// back; and motion off (a zero duration) is the instant removal it asks
    /// for.
    fn close_fade_eligible(&self, id: u32) -> bool {
        use smithay::wayland::seat::WaylandFocus as _;
        let blanked = self.udev.as_ref().is_some_and(|udev| udev.blanked);
        if !fade_visible(self.locked, blanked, self.ghost_motion()) {
            return false;
        }
        let Some(view) = self.views.get(id) else {
            return false;
        };
        view.mapped
            && view.visible
            && !view.minimized
            && view.capture_allowed
            && view.window.wl_surface().is_some()
    }

    /// Mark a closed view for a windowsOut fade. Returns true when a snapshot
    /// was queued in `closing_views`; the view itself is already removed from
    /// `views` and `space` so nothing can observe a closed window as live.
    pub(crate) fn defer_close_for_fade(&mut self, id: u32) -> bool {
        if !self.close_fade_eligible(id) {
            return false;
        }
        let Some(view) = self.views.get(id) else {
            return false;
        };
        if view.box_.width <= 0 || view.box_.height <= 0 {
            return false;
        }
        let entry = ClosingView {
            id,
            window: view.window.clone(),
            box_: view.box_,
            capture_allowed: view.capture_allowed,
            queued_at: std::time::Instant::now(),
            // The box the ghost is drawn at, in the same four-bytes-a-pixel
            // arithmetic `Ghost::bytes` uses for the kept frame: the queue
            // is bounded on the picture it will pin, not on the (small)
            // metadata it holds now.
            bytes: crate::ghost::closing_box_bytes(view.box_),
        };
        if let Some(existing) = self.closing_views.iter_mut().find(|c| c.id == id) {
            *existing = entry;
        } else {
            self.closing_views.push(entry);
        }
        self.trim_closing_views();
        self.needs_render = true;
        true
    }

    /// Bound the closing queue by the same count and byte budget as the
    /// ghosts it feeds, oldest (earliest-queued) first.
    ///
    /// `defer_close_for_fade` holds a `Window` clone per queued close, which
    /// pins its dead surface and buffers, and the queue drains two
    /// photographs a pass — so a burst of closes bigger than the ghost budget
    /// held that memory hostage past the ghost cap round 1 set, waiting for
    /// passes that take two at a time. The newest entry is always kept, the
    /// way `ghosts_to_evict` keeps the newest ghost: a single close still
    /// fades. The bytes figure is the box the ghost will pin (`ClosingView::
    /// bytes`), the same accounting the kept frames use.
    fn trim_closing_views(&mut self) {
        let sizes: Vec<usize> = self
            .closing_views
            .iter()
            .map(|closing| closing.bytes)
            .collect();
        let evict = crate::ghost::ghosts_to_evict(
            &sizes,
            crate::ghost::GHOST_BUDGET_BYTES,
            crate::ghost::GHOST_MAX,
        );
        if evict > 0 {
            tracing::debug!(
                "windowsOut: dropping {evict} queued close(s) to stay inside the ghost budget"
            );
            self.closing_views.drain(..evict);
        }
    }

    /// Photograph every closing view owed a snapshot and turn each into a
    /// ghost. Returns true when at least one ghost was produced so backends that
    /// already built `Frame` can refresh `frame.ghosts` for the current pass.
    pub(crate) fn snapshot_closing_views<R, B>(&mut self, renderer: &mut R) -> bool
    where
        R: smithay::backend::renderer::Renderer
            + smithay::backend::renderer::Bind<B>
            + smithay::backend::renderer::Offscreen<B>
            + smithay::backend::renderer::ExportMem
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::ImportDma
            + crate::background_effect::BackgroundEffectRenderer,
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let pending = std::mem::take(&mut self.closing_views);
        if pending.is_empty() {
            return false;
        }
        let motion = self.ghost_motion();
        if self.locked || motion.duration.is_zero() {
            return false;
        }
        let mut added = false;
        let mut taken = 0usize;
        for closing in pending {
            if closing.queued_at.elapsed() >= motion.duration {
                continue;
            }
            if taken >= SNAPSHOTS_PER_PASS {
                // Each snapshot is an offscreen composite and a full readback,
                // so a burst of closes — a workspace's windows all going at
                // once — is spread over the next frames instead of stalling
                // this one on all of them. What is still owed a fade waits in
                // `closing_views` and expires there if its motion runs out
                // first.
                self.closing_views.push(closing);
                continue;
            }
            taken += 1;
            // The fade clock runs from the close (`queued_at`), not from
            // this photograph: a burst spreads over passes, and dating the
            // ghost from now would hand the last close in the burst a full
            // extra fade and one whose motion already ran out while waiting
            // for its turn a fresh one.
            if self.snapshot_one_ghost::<R, B>(closing, motion, renderer) {
                added = true;
            }
        }
        if !self.closing_views.is_empty() {
            self.needs_render = true;
        }
        if added || !self.ghosts.is_empty() {
            self.needs_render = true;
        }
        added
    }

    /// One closing window: read its pixels back and keep them as a ghost. A
    /// surface that died or had empty geometry leaves no ghost.
    fn snapshot_one_ghost<R, B>(
        &mut self,
        closing: ClosingView,
        motion: crate::ghost::GhostMotion,
        renderer: &mut R,
    ) -> bool
    where
        R: smithay::backend::renderer::Renderer
            + smithay::backend::renderer::Bind<B>
            + smithay::backend::renderer::Offscreen<B>
            + smithay::backend::renderer::ExportMem
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::ImportDma
            + crate::background_effect::BackgroundEffectRenderer,
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let bbox = smithay::utils::Rectangle::<i32, smithay::utils::Logical>::new(
            (closing.box_.x, closing.box_.y).into(),
            (closing.box_.width, closing.box_.height).into(),
        );
        if bbox.size.w <= 0 || bbox.size.h <= 0 || self.locked {
            return false;
        }
        let location = bbox.loc.to_f64();
        let drawn = bbox.size;
        let slide_dx = self.close_slide_distance(&bbox, motion.style);

        // The readback is a mapping that dies with the capture target, and the
        // ghost's buffer is its own copy of the picture, so the frame is taken
        // straight from the mapping here rather than through an intermediate
        // full-window `Vec`: one copy of `W*H*4` bytes per close, not two.
        let mut ghost = None;
        let result = self.read_window_pixels_for::<R, B, _>(
            &closing.window,
            closing.capture_allowed,
            renderer,
            |pixels, size| {
                if size.w > 0 && size.h > 0 {
                    ghost = Some(crate::ghost::Ghost::new_at(
                        pixels,
                        size,
                        location,
                        drawn,
                        motion,
                        slide_dx,
                        closing.queued_at,
                    ));
                }
                Ok(())
            },
        );
        if let Err(e) = result {
            tracing::debug!("windowsOut: no snapshot of view {}: {e}", closing.id);
            return false;
        }
        let Some(ghost) = ghost else {
            return false;
        };
        tracing::debug!(
            "windowsOut: view {} fades over {}ms ({:?})",
            closing.id,
            motion.duration.as_millis(),
            motion.style
        );
        self.ghosts.push(ghost);
        self.trim_ghosts();
        true
    }

    /// Keep the kept frames inside the module's byte and count budget, oldest
    /// first: a ghost's fade has been running since it was taken, so the
    /// oldest is the one closest to going anyway.
    fn trim_ghosts(&mut self) {
        let sizes: Vec<usize> = self.ghosts.iter().map(|ghost| ghost.bytes).collect();
        let evict = crate::ghost::ghosts_to_evict(
            &sizes,
            crate::ghost::GHOST_BUDGET_BYTES,
            crate::ghost::GHOST_MAX,
        );
        if evict > 0 {
            tracing::debug!(
                "windowsOut: dropping {evict} kept frame(s) to stay inside the ghost budget"
            );
            self.ghosts.drain(..evict);
        }
    }

    /// How far a slide carries a closing window: off the nearer horizontal
    /// edge of the output it was on, the direction the shell's entrance slide
    /// comes from reversed. Zero for a style that does not slide, or a window
    /// on no output.
    fn close_slide_distance(
        &self,
        bbox: &smithay::utils::Rectangle<i32, smithay::utils::Logical>,
        style: crate::ghost::OutStyle,
    ) -> f64 {
        if !matches!(
            style,
            crate::ghost::OutStyle::Slide | crate::ghost::OutStyle::Slidefade
        ) {
            return 0.0;
        }
        let Some(output) = self.space.outputs().find(|o| {
            self.space
                .output_geometry(o)
                .map(|g| g.overlaps(*bbox))
                .unwrap_or(false)
        }) else {
            return 0.0;
        };
        let Some(g) = self.space.output_geometry(output) else {
            return 0.0;
        };
        let bx = i64::from(bbox.loc.x);
        let bw = i64::from(bbox.size.w);
        let gx = i64::from(g.loc.x);
        let gw = i64::from(g.size.w);
        let centre = bx + bw / 2;
        let out_centre = gx + gw / 2;
        if centre < out_centre {
            -((bx + bw - gx) as f64)
        } else {
            (gx + gw - bx) as f64
        }
    }

    /// Dismiss child XDG popups attached to `root`, release any active popup
    /// pointer/keyboard grabs targeting `root` or its popups, and clear
    /// keyboard focus if it landed on `root` or one of its popups.
    pub(crate) fn dismiss_surface_popups_and_focus(
        &mut self,
        root: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        let popups: Vec<_> = smithay::desktop::PopupManager::popups_for_surface(root)
            .map(|(popup, _)| popup)
            .collect();
        let popup_surfaces: Vec<_> = popups
            .iter()
            .map(|popup| popup.wl_surface().clone())
            .collect();
        let matches_tree =
            |surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface| {
                surface == root || popup_surfaces.iter().any(|p| p == surface)
            };

        let keyboard_on_popup = self.seat.get_keyboard().is_some_and(|keyboard| {
            keyboard
                .current_focus()
                .as_ref()
                .is_some_and(|focus| popup_surfaces.iter().any(|p| focus.is_surface(p)))
        });

        if !popups.is_empty() {
            if let Some(pointer) = self.seat.get_pointer() {
                let pointer_on_tree = pointer.current_focus().as_ref().is_some_and(matches_tree);
                if pointer.is_grabbed() && (pointer_on_tree || keyboard_on_popup) {
                    pointer.unset_grab(
                        self,
                        smithay::utils::SERIAL_COUNTER.next_serial(),
                        smithay::backend::input::InputTime::now(),
                    );
                }
            }
            for popup in popups {
                let _ = smithay::desktop::PopupManager::dismiss_popup(root, &popup);
            }
            self.popups.cleanup();
        }

        if let Some(keyboard) = self.seat.get_keyboard() {
            if keyboard
                .current_focus()
                .as_ref()
                .is_some_and(|focus| matches_tree(focus.surface()))
            {
                if keyboard.is_grabbed() {
                    keyboard.unset_grab(self);
                }
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                keyboard.set_focus(
                    self,
                    Option::<crate::keyboard_focus::KeyboardFocus>::None,
                    serial,
                );
            }
        }
    }

    /// Give the keyboard back when a popup that held it is destroyed.
    ///
    /// A menu that dies under the keyboard — its client crashed, or the seat
    /// released the grab — leaves the seat naming a surface that can no longer
    /// be sent an enter: every keystroke after it is dropped until something
    /// unrelated moves the focus, which on a desktop means a click. Smithay
    /// does not clean this up by itself. A popup's keyboard grab carries the
    /// grab's *root* as its start focus, so the grab outlives its own popup,
    /// and `PopupKeyboardGrab` swallows the focus changes the compositor makes
    /// while it lives: the grab has to go first for a new focus to land.
    ///
    /// The successor is the front of the desk, which is the window the menu was
    /// opened from. Nothing focused means nothing to repair, so a second report
    /// of the same destroy — a popup inside a toplevel that is closing anyway —
    /// changes nothing.
    pub(crate) fn give_back_popup_keyboard(&mut self, gone: &WlSurface) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        // Front first: `elements` runs bottom to top. Read through
        // `for_window`, which refuses override-redirect X11 windows: they are
        // in the space but are no view, and a menu must never be handed the
        // keyboard here — that is how a closing popup ended up focusing the
        // topmost menu instead of the window it came from.
        let live: Vec<_> = self
            .space
            .elements()
            .rev()
            .filter_map(crate::keyboard_focus::KeyboardFocus::for_window)
            .collect();
        let target = crate::keyboard_focus::KeyboardFocus::successor(
            keyboard.current_focus().as_ref(),
            gone,
            &live,
        );
        let focus = match target {
            crate::keyboard_focus::Successor::Keep => return,
            crate::keyboard_focus::Successor::To(focus) => Some(focus),
            crate::keyboard_focus::Successor::Clear => None,
        };
        if keyboard.is_grabbed() {
            keyboard.unset_grab(self);
        }
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        keyboard.set_focus(self, focus, serial);
    }

    /// Shared teardown for closing or unmapping a live managed view: clear ANR
    /// tracking, notify foreign-toplevel lists, dismiss child popups/grabs,
    /// release pointer captures and active drags, clear keyboard focus if held
    /// by `window`, and announce `view.removed`.
    fn detach_live_view(
        &mut self,
        id: u32,
        window: &smithay::desktop::Window,
        foreign: Option<&smithay::wayland::foreign_toplevel_list::ForeignToplevelHandle>,
        announced: bool,
    ) {
        self.anr_pending.remove(&id);
        if self.anr_flagged.remove(&id).is_some() {
            self.notify(&Event::ViewAnrResolved { id });
        }
        if let Some(foreign) = foreign {
            foreign.send_closed();
        }
        self.foreign_management_state.remove(id);
        self.release_capture_of(id);
        // A closed or unmapped window cannot be the fullscreen HDR one any more.
        self.auto_hdr_pending = true;

        // A resize or move in progress belongs to a surface that is going
        // away. The grab is discarded by Smithay on the next pointer event
        // because its focus is dead, but the compositor's own record has to go
        // too or it names a view that is no longer mapped.
        if self.pointer_drag.as_ref().is_some_and(|drag| drag.id == id) {
            if self
                .pointer_drag
                .as_ref()
                .is_some_and(|drag| drag.client_requested)
            {
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.unset_grab(
                        self,
                        smithay::utils::SERIAL_COUNTER.next_serial(),
                        smithay::backend::input::InputTime::now(),
                    );
                }
            } else {
                self.finish_pointer_drag();
            }
        }

        // Dismiss open popups + grabs and clear dead keyboard focus.
        {
            use smithay::wayland::seat::WaylandFocus as _;
            if let Some(surface) = window.wl_surface() {
                let root = surface.into_owned();
                self.dismiss_surface_popups_and_focus(&root);
            }
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            let was_focused = keyboard
                .current_focus()
                .zip(crate::keyboard_focus::KeyboardFocus::for_window(window))
                .is_some_and(|(current, target)| current == target);
            if was_focused {
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                keyboard.set_focus(
                    self,
                    Option::<crate::keyboard_focus::KeyboardFocus>::None,
                    serial,
                );
            }
        }

        self.needs_render = true;
        if announced {
            self.notify(&Event::ViewRemoved { id });
        }
        if self.focused == id {
            self.notify_focus(NO_VIEW);
        }
        let _ = self.refresh_pointer_focus();
    }

    /// Tear down a managed XDG view that committed a null buffer to unmap while
    /// keeping its `WlSurface` and role alive so a later buffer commit re-maps.
    pub(crate) fn unmap_managed_view(&mut self, id: u32) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        if !view.mapped {
            return;
        }
        let window = view.window.clone();
        let foreign = view.foreign.clone();

        self.space.unmap_elem(&window);
        if let Some(view) = self.views.get_mut(id) {
            view.reset_for_unmap();
        }
        self.closing_views.retain(|closing| closing.id != id);
        self.detach_live_view(id, &window, foreign.as_ref(), true);
    }

    /// Tear down a managed XDG or XWayland view once its window is destroyed or
    /// unmapped: queue any `windowsOut` snapshot, unmap and remove from
    /// `views`/`space` immediately, notify foreign-toplevel lists, release
    /// pointer captures and active drags, clear dead keyboard focus, and
    /// announce `view.removed`.
    pub(crate) fn close_managed_view(&mut self, id: u32) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let window = view.window.clone();
        let announced = view.mapped;
        let foreign = view.foreign.clone();

        let _ = self.defer_close_for_fade(id);
        self.space.unmap_elem(&window);
        self.views.remove(id);
        self.detach_live_view(id, &window, foreign.as_ref(), announced);
    }

    /// Drop ghosts whose fade is spent and expire un-snapshotted closing views
    /// that can no longer fade (e.g. while locked or blanked).
    ///
    /// Called once per presented round by `advance_fades`, before any output
    /// is built — not from `ghosts_for`, which runs per output and per capture
    /// and would re-arm the global render flag from a screencopy build. That
    /// is why this no longer sets `needs_render`: the round that dropped them
    /// has already decided what to draw, and the outputs the ghosts were on
    /// are dirtied by `advance_fades`.
    pub(crate) fn expire_ghosts(&mut self) {
        self.ghosts
            .retain(|ghost| ghost.sample(ghost.started.elapsed()).is_some());
        if !self.closing_views.is_empty() {
            let motion = self.ghost_motion();
            if self.locked || motion.duration.is_zero() {
                self.closing_views.clear();
            } else {
                self.closing_views
                    .retain(|closing| closing.queued_at.elapsed() < motion.duration);
            }
        }
    }

    /// Drop every kept frame and every queued close.
    ///
    /// The only drain for both is the render path — `snapshot_closing_views`
    /// photographs a queued close and `ghosts_for` expires spent fades — and
    /// the backends return before either while the screens are blanked. So a
    /// close queued just before a blank, or a fade still on screen when the
    /// screens went off, would otherwise keep its `Window` and its read-back
    /// buffers for as long as the desk stays dark. Nothing on a dark screen can
    /// be seen to fade, so there is nothing to keep.
    pub(crate) fn drop_fade_frames(&mut self) {
        self.ghosts.clear();
        self.closing_views.clear();
    }

    /// Whether a `windowsOut` fade is still owed a frame: a kept ghost whose
    /// fade has not run out, or a queued close not yet photographed and not
    /// yet past its motion.
    ///
    /// The pacing timer's question. A ghost sampled past its duration is
    /// spent (`Ghost::sample` is `None`) even though `expire_ghosts` may not
    /// have run yet, and a queued close past its motion can no longer fade
    /// either — the same two tests `expire_ghosts` retains on. Counting
    /// either would re-arm the timer for a frame that draws nothing more.
    pub(crate) fn fade_in_flight(&self) -> bool {
        if self
            .ghosts
            .iter()
            .any(|ghost| ghost.sample(ghost.started.elapsed()).is_some())
        {
            return true;
        }
        if self.closing_views.is_empty() {
            return false;
        }
        let motion = self.ghost_motion();
        !self.locked
            && !motion.duration.is_zero()
            && self
                .closing_views
                .iter()
                .any(|closing| closing.queued_at.elapsed() < motion.duration)
    }

    /// Arm the pacing timer for the next ghost/fade step, if one is owed.
    ///
    /// A fade is sampled from the clock at frame-build time, and nothing else
    /// on an idle desk asks for the next frame: no client commits, so no
    /// vblank chain runs, and the empty pass that ends in `udev.rs`'s
    /// "nothing to draw" is the last driver there is. Without this a close
    /// fade froze at its first sampled alpha — and its kept frame, and the
    /// `Window` a queued close holds, stayed alive — until something
    /// unrelated woke the desk. The interval is the refresh period: a fade
    /// is a per-frame ease, and a step finer than the screen cannot be seen.
    ///
    /// An already-armed timer is a step already owed, so it is left alone —
    /// re-arming on every frame would push the step out by a full period per
    /// frame and the fade would crawl. A refused arm is surfaced like the
    /// other presentation timers, not silently dropped.
    pub(crate) fn arm_fade_pacing(&mut self) {
        if self.fade_watch {
            return;
        }
        if !self.fade_in_flight()
            && !self
                .fades
                .any_in_flight(self.config.motion.as_ref(), std::time::Instant::now())
        {
            return;
        }
        let interval = self.frame_interval();
        if self.fade_timer.arm(&self.loop_handle, interval) {
            self.fade_watch = true;
        } else {
            tracing::warn!(
                "windowsOut/fade: the next fade step in {interval:?} could not be \
                 scheduled; an in-flight fade will stay on its current frame \
                 until something else draws"
            );
        }
    }

    /// One turn of the fade pacing: draw the step that has come due.
    ///
    /// Building the frame is what advances every fade — ghosts are sampled,
    /// dim opacities eased and popup alphas computed there, and the expiry
    /// that drops a spent ghost and a still-queued close runs there too. The
    /// timer therefore only has to make sure a frame gets built; the next
    /// step is armed from the `Frame` that step produced, the same contract
    /// the animated cursor uses. Nothing in flight stops the pacing rather
    /// than redrawing an empty desk at the refresh rate for ever.
    pub(crate) fn fade_tick(&mut self) {
        self.fade_watch = false;
        self.needs_render = true;
        self.render_if_needed();
        let _ = self.display_handle.flush_clients();
    }

    /// The ghosts that fall on this output, as draw descriptions: the rest
    /// sampled at their current fade and made output-relative and physical,
    /// the way a window's placement is. A locked session draws none — the
    /// lock screen is the only thing on screen.
    ///
    /// Pure projection: spent ghosts were dropped once by `advance_fades` at
    /// the start of the presented round, so a capture build sampling here
    /// changes nothing.
    pub(crate) fn ghosts_for(
        &mut self,
        output_geometry: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
        scale: f64,
    ) -> Vec<crate::render::GhostDraw> {
        if self.locked {
            return Vec::new();
        }
        let mut draws = Vec::new();
        for ghost in &self.ghosts {
            let Some(sample) = ghost.sample(ghost.started.elapsed()) else {
                continue;
            };
            let bbox = smithay::utils::Rectangle::<i32, smithay::utils::Logical>::new(
                ghost.location.to_i32_round(),
                ghost.size,
            );
            if !output_geometry.overlaps(bbox) {
                continue;
            }
            draws.push(crate::render::GhostDraw {
                buffer: ghost.buffer.clone(),
                location: (ghost.location - output_geometry.loc.to_f64()).to_physical(scale),
                size: ghost.size,
                src: ghost.src,
                id: ghost.id.clone(),
                alpha: sample.alpha,
                scale: sample.scale,
                dx: sample.dx * scale,
            });
        }
        draws
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
    use smithay::reexports::calloop::EventLoop;
    use smithay::reexports::wayland_server::Display;
    use smithay::utils::Transform;
    use wayland_client::backend::WaylandError;
    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
    };
    use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
    use wayland_protocols::xdg::decoration::zv1::client::{
        zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
    };
    use wayland_protocols::xdg::shell::client::{
        xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
    };
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1, zwlr_layer_surface_v1,
    };

    use super::*;

    #[derive(Default)]
    struct TestClient {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
        layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
        last_serial: Option<u32>,
        last_popup_serial: Option<u32>,
        last_layer_serial: Option<u32>,
        popup_done_count: usize,
        last_decoration_mode: Option<zxdg_toplevel_decoration_v1::Mode>,
        last_toplevel_states: Vec<xdg_toplevel::State>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for TestClient {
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
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                    }
                    "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
                    "xdg_wm_base" => {
                        state.wm_base = Some(registry.bind(name, version.min(6), qh, ()));
                    }
                    "zxdg_decoration_manager_v1" => {
                        state.decoration_manager =
                            Some(registry.bind(name, version.min(1), qh, ()));
                    }
                    "zwlr_layer_shell_v1" => {
                        state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for TestClient {
        fn event(
            _: &mut Self,
            wm_base: &xdg_wm_base::XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                wm_base.pong(serial);
            }
        }
    }

    impl Dispatch<xdg_surface::XdgSurface, ()> for TestClient {
        fn event(
            state: &mut Self,
            _: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                state.last_serial = Some(serial);
            }
        }
    }

    impl Dispatch<xdg_surface::XdgSurface, bool> for TestClient {
        fn event(
            state: &mut Self,
            _: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &bool,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                state.last_popup_serial = Some(serial);
            }
        }
    }

    impl Dispatch<xdg_toplevel::XdgToplevel, ()> for TestClient {
        fn event(
            state: &mut Self,
            _: &xdg_toplevel::XdgToplevel,
            event: xdg_toplevel::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_toplevel::Event::Configure { states, .. } = event {
                state.last_toplevel_states = states
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter_map(|&chunk| {
                        let raw = u32::from_ne_bytes(chunk);
                        xdg_toplevel::State::try_from(raw).ok()
                    })
                    .collect();
            }
        }
    }

    impl Dispatch<xdg_popup::XdgPopup, ()> for TestClient {
        fn event(
            state: &mut Self,
            _: &xdg_popup::XdgPopup,
            event: xdg_popup::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_popup::Event::PopupDone = event {
                state.popup_done_count += 1;
            }
        }
    }

    impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for TestClient {
        fn event(
            state: &mut Self,
            _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
            event: zxdg_toplevel_decoration_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zxdg_toplevel_decoration_v1::Event::Configure {
                mode: WEnum::Value(mode),
            } = event
            {
                state.last_decoration_mode = Some(mode);
            }
        }
    }

    impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for TestClient {
        fn event(
            state: &mut Self,
            layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
                state.last_layer_serial = Some(serial);
                let _ = layer_surface;
            }
        }
    }

    delegate_noop!(TestClient: ignore wl_compositor::WlCompositor);
    delegate_noop!(TestClient: ignore wl_shm::WlShm);
    delegate_noop!(TestClient: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(TestClient: ignore wl_surface::WlSurface);
    delegate_noop!(TestClient: ignore wl_buffer::WlBuffer);
    delegate_noop!(TestClient: ignore xdg_positioner::XdgPositioner);
    delegate_noop!(TestClient: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
    delegate_noop!(TestClient: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

    fn pump(
        event_loop: &mut EventLoop<'static, ViewportState>,
        state: &mut ViewportState,
        connection: &Connection,
        queue: &mut EventQueue<TestClient>,
        client: &mut TestClient,
    ) {
        for _ in 0..8 {
            let _ = connection.flush();
            let _ = event_loop.dispatch(Duration::from_millis(1), state);
            let _ = state.display_handle.flush_clients();
            if let Some(guard) = connection.prepare_read() {
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(err) => panic!("client read failed: {err}"),
                }
            }
            let _ = queue.dispatch_pending(client);
        }
    }

    fn make_shm_buffer(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<TestClient>,
        width: i32,
        height: i32,
        tag: &str,
    ) -> wl_buffer::WlBuffer {
        let stride = width * 4;
        let len = (stride * height) as usize;
        let path = std::env::temp_dir().join(format!(
            "viewport-ghost-unit-{}-{tag}.shm",
            std::process::id()
        ));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("open shm backing file");
        let _ = std::fs::remove_file(&path);
        file.write_all(&vec![0xffu8; len]).expect("write shm");
        file.rewind().expect("rewind shm");
        let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
        pool.destroy();
        buffer
    }

    struct Harness {
        event_loop: EventLoop<'static, ViewportState>,
        state: ViewportState,
        output: Output,
        connection: Connection,
        queue: EventQueue<TestClient>,
        client: TestClient,
        ipc_socket: std::path::PathBuf,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.ipc_socket);
            if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
                let wayland = std::path::PathBuf::from(runtime).join(&self.state.socket_name);
                let _ = std::fs::remove_file(&wayland);
                let lock = wayland.with_extension("lock");
                let _ = std::fs::remove_file(lock);
            }
        }
    }

    impl Harness {
        fn new(tag: &str) -> Self {
            let mut event_loop = EventLoop::<ViewportState>::try_new().expect("event loop");
            let display = Display::<ViewportState>::new().expect("display");
            let mut dh = display.handle();
            let ipc_socket = std::env::temp_dir().join(format!(
                "viewport-ghost-unit-{}-{tag}.sock",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&ipc_socket);
            let mut state =
                ViewportState::new(&mut event_loop, display, Some(ipc_socket.clone()), false)
                    .expect("state");

            let output = Output::new(
                "UNIT-1".to_owned(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Viewport".to_owned(),
                    model: "Unit".to_owned(),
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
            state.map_output_at(&output, (0, 0));

            let (server_stream, client_stream) = UnixStream::pair().expect("unix stream pair");
            dh.insert_client(
                server_stream,
                Arc::new(crate::state::ClientState::default()),
            )
            .expect("insert client");

            let connection = Connection::from_socket(client_stream).expect("client connection");
            let mut queue = connection.new_event_queue();
            let qh = queue.handle();
            connection.display().get_registry(&qh, ());
            let mut client = TestClient::default();
            pump(
                &mut event_loop,
                &mut state,
                &connection,
                &mut queue,
                &mut client,
            );

            Self {
                event_loop,
                state,
                output,
                connection,
                queue,
                client,
                ipc_socket,
            }
        }

        fn pump(&mut self) {
            pump(
                &mut self.event_loop,
                &mut self.state,
                &self.connection,
                &mut self.queue,
                &mut self.client,
            );
        }

        fn create_and_map(
            &mut self,
            width: i32,
            height: i32,
            tag: &str,
        ) -> (
            u32,
            wl_surface::WlSurface,
            xdg_surface::XdgSurface,
            xdg_toplevel::XdgToplevel,
            wl_buffer::WlBuffer,
        ) {
            let qh = self.queue.handle();
            let compositor = self.client.compositor.as_ref().expect("compositor").clone();
            let wm_base = self.client.wm_base.as_ref().expect("wm_base").clone();
            let shm = self.client.shm.as_ref().expect("shm").clone();

            let surface = compositor.create_surface(&qh, ());
            let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg_surface.get_toplevel(&qh, ());
            toplevel.set_app_id(format!("unit-{tag}"));
            surface.commit();
            self.pump();

            let serial = self.client.last_serial.take().expect("initial configure");
            xdg_surface.ack_configure(serial);
            let buffer = make_shm_buffer(&shm, &qh, width, height, tag);
            surface.attach(Some(&buffer), 0, 0);
            surface.commit();
            self.pump();

            let id = self
                .state
                .views
                .iter()
                .find(|v| v.mapped && v.app_id() == format!("unit-{tag}"))
                .expect("mapped view")
                .id;
            self.state.handle_request(viewport_ipc::Request::ViewLayout(
                viewport_ipc::request::ViewLayout {
                    id,
                    box_: viewport_ipc::geometry::PartialBox {
                        x: Some(10),
                        y: Some(20),
                        width: Some(width),
                        height: Some(height),
                    },
                    scale: None,
                    clip: None,
                    frame: None,
                    floating: false,
                    square: false,
                },
            ));
            self.pump();
            (id, surface, xdg_surface, toplevel, buffer)
        }
    }

    #[test]
    fn unmap_managed_view_detaches_and_resets_until_remapped() {
        let mut h = Harness::new("unmap");
        let (id, surface, xdg_surface, toplevel, buffer1) = h.create_and_map(100, 80, "unmap");
        assert_eq!(
            h.state.window_capture_geometry(id).map(|g| g.size),
            Some((100, 80).into())
        );

        // Request xdg_decoration so we verify decoration_mode survives remap.
        let decoration = {
            let qh = h.queue.handle();
            h.client
                .decoration_manager
                .as_ref()
                .expect("decoration manager")
                .get_toplevel_decoration(&toplevel, &qh, ())
        };
        h.pump();
        let dec_serial = h.client.last_serial.take().expect("decoration configure");
        xdg_surface.ack_configure(dec_serial);
        surface.commit();
        h.pump();
        assert_eq!(
            h.client.last_decoration_mode,
            Some(zxdg_toplevel_decoration_v1::Mode::ServerSide)
        );

        // Attach a child popup and simulate active ANR state before unmap.
        let (popup_surface, popup_xdg, popup) = {
            let qh = h.queue.handle();
            let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
            let compositor = h.client.compositor.as_ref().expect("compositor").clone();
            let positioner = wm_base.create_positioner(&qh, ());
            positioner.set_size(40, 40);
            positioner.set_anchor_rect(10, 10, 1, 1);
            let ps = compositor.create_surface(&qh, ());
            let px = wm_base.get_xdg_surface(&ps, &qh, true);
            let p = px.get_popup(Some(&xdg_surface), &positioner, &qh, ());
            positioner.destroy();
            ps.commit();
            (ps, px, p)
        };
        h.pump();
        let p_serial = h.client.last_popup_serial.take().expect("popup configure");
        popup_xdg.ack_configure(p_serial);
        let popup_buf = {
            let qh = h.queue.handle();
            let shm = h.client.shm.as_ref().expect("shm").clone();
            make_shm_buffer(&shm, &qh, 40, 40, "popup")
        };
        popup_surface.attach(Some(&popup_buf), 0, 0);
        popup_surface.commit();
        h.pump();

        h.state.anr_pending.insert(id, std::time::Instant::now());
        h.state.anr_flagged.insert(id, std::time::Instant::now());
        h.state
            .handle_request(viewport_ipc::Request::ViewFocus { id });
        assert_eq!(h.state.focused, id);
        h.pump();

        // Commit a null buffer to unmap while preserving the surface & role.
        // No configure may be emitted on the null-buffer unmap commit itself.
        h.client.last_serial = None;
        h.client.last_decoration_mode = None;
        surface.attach(None, 0, 0);
        surface.commit();
        h.pump();

        assert!(
            h.client.last_serial.is_none(),
            "null-buffer unmap commit must not prematurely fire initial configure"
        );
        let view = h.state.views.get(id).expect("view slot kept for remap");
        assert!(!view.mapped, "null buffer must clear mapped");
        assert!(!view.placed, "null buffer must clear placed");
        assert!(
            view.foreign.is_none(),
            "null buffer must drop foreign handle"
        );
        assert_eq!(h.state.space.elements().count(), 0);
        assert!(h.state.window_capture_geometry(id).is_none());
        assert!(!h.state.anr_pending.contains_key(&id));
        assert!(!h.state.anr_flagged.contains_key(&id));
        assert!(h.client.popup_done_count >= 1, "unmap must dismiss popups");

        // Stale ViewLayout and ViewFocus while unmapped must not map or focus.
        h.state.handle_request(viewport_ipc::Request::ViewLayout(
            viewport_ipc::request::ViewLayout {
                id,
                box_: viewport_ipc::geometry::PartialBox {
                    x: Some(0),
                    y: Some(0),
                    width: Some(100),
                    height: Some(80),
                },
                scale: None,
                clip: None,
                frame: None,
                floating: false,
                square: false,
            },
        ));
        h.state
            .handle_request(viewport_ipc::Request::ViewFocus { id });
        assert_eq!(h.state.space.elements().count(), 0);
        assert_eq!(h.state.focused, NO_VIEW);

        // Re-map via compliant unbuffered initial commit -> receives configure
        // with preserved ServerSide decoration mode -> attach new buffer.
        surface.commit();
        h.pump();
        let serial = h.client.last_serial.take().expect("remap configure");
        assert_eq!(
            h.client.last_decoration_mode,
            Some(zxdg_toplevel_decoration_v1::Mode::ServerSide),
            "remap configure must re-seed server decoration mode"
        );
        toplevel.set_app_id("unit-unmap".to_owned());
        xdg_surface.ack_configure(serial);
        let qh = h.queue.handle();
        let shm = h.client.shm.as_ref().expect("shm");
        let buffer2 = make_shm_buffer(shm, &qh, 120, 90, "remap");
        surface.attach(Some(&buffer2), 0, 0);
        surface.commit();
        h.pump();

        assert!(h.state.views.get(id).expect("view").mapped);
        h.state.handle_request(viewport_ipc::Request::ViewLayout(
            viewport_ipc::request::ViewLayout {
                id,
                box_: viewport_ipc::geometry::PartialBox {
                    x: Some(20),
                    y: Some(30),
                    width: Some(120),
                    height: Some(90),
                },
                scale: None,
                clip: None,
                frame: None,
                floating: false,
                square: false,
            },
        ));
        assert_eq!(
            h.state.window_capture_geometry(id).map(|g| g.size),
            Some((120, 90).into())
        );

        drop((
            popup_buf,
            popup,
            popup_xdg,
            popup_surface,
            decoration,
            buffer1,
            buffer2,
            toplevel,
            xdg_surface,
            surface,
        ));
        let _ = &h.output;
    }

    #[test]
    fn view_layout_sets_and_unsets_xdg_tiled_states() {
        let mut h = Harness::new("tiled-states");
        let (id, surface, xdg_surface, toplevel, buffer) = h.create_and_map(200, 150, "tiled");
        assert!(
            h.client
                .last_toplevel_states
                .contains(&xdg_toplevel::State::TiledLeft)
                && h.client
                    .last_toplevel_states
                    .contains(&xdg_toplevel::State::TiledRight)
                && h.client
                    .last_toplevel_states
                    .contains(&xdg_toplevel::State::TiledTop)
                && h.client
                    .last_toplevel_states
                    .contains(&xdg_toplevel::State::TiledBottom),
            "tiled view_layout must advertise all Tiled* states: {:?}",
            h.client.last_toplevel_states
        );

        // Switching to floating at the same dimensions must still configure to
        // clear Tiled* states.
        h.state.handle_request(viewport_ipc::Request::ViewLayout(
            viewport_ipc::request::ViewLayout {
                id,
                box_: viewport_ipc::geometry::PartialBox {
                    x: Some(10),
                    y: Some(20),
                    width: Some(200),
                    height: Some(150),
                },
                scale: None,
                clip: None,
                frame: None,
                floating: true,
                square: false,
            },
        ));
        h.pump();
        assert!(
            !h.client
                .last_toplevel_states
                .contains(&xdg_toplevel::State::TiledLeft),
            "floating view_layout must unset Tiled* states: {:?}",
            h.client.last_toplevel_states
        );

        drop((buffer, toplevel, xdg_surface, surface));
    }

    #[test]
    fn layer_surface_null_buffer_unmap_clears_focus_and_allows_remap() {
        let mut h = Harness::new("layer-unmap");
        let qh = h.queue.handle();
        let compositor = h.client.compositor.as_ref().expect("compositor").clone();
        let layer_shell = h.client.layer_shell.as_ref().expect("layer_shell").clone();
        let shm = h.client.shm.as_ref().expect("shm").clone();

        let surface = compositor.create_surface(&qh, ());
        let layer = layer_shell.get_layer_surface(
            &surface,
            None,
            wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer::Overlay,
            "unit-layer".to_owned(),
            &qh,
            (),
        );
        layer.set_size(200, 100);
        layer.set_keyboard_interactivity(
            wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        );
        surface.commit();
        h.pump();

        let serial = h.client.last_layer_serial.take().expect("layer configure");
        layer.ack_configure(serial);
        let buf1 = make_shm_buffer(&shm, &qh, 200, 100, "layer1");
        surface.attach(Some(&buf1), 0, 0);
        surface.commit();
        h.pump();

        assert!(
            h.state
                .seat
                .get_keyboard()
                .and_then(|k| k.current_focus())
                .is_some(),
            "exclusive layer surface took keyboard focus"
        );

        // Null-buffer unmap must NOT emit configure on the unmap commit itself,
        // and must clear stale keyboard focus from the unmapped layer surface.
        h.client.last_layer_serial = None;
        surface.attach(None, 0, 0);
        surface.commit();
        h.pump();
        assert!(
            h.client.last_layer_serial.is_none(),
            "layer null-buffer unmap must not fire premature configure"
        );
        assert!(
            h.state
                .seat
                .get_keyboard()
                .and_then(|k| k.current_focus())
                .is_none(),
            "unmapped layer surface must release keyboard focus"
        );

        // Re-map with an unbuffered initial commit (re-applying double-buffered
        // layer state cleared by unmap) -> gets configure -> attaches new buffer.
        layer.set_size(200, 100);
        layer.set_keyboard_interactivity(
            wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        );
        surface.commit();
        h.pump();
        let serial2 = h
            .client
            .last_layer_serial
            .take()
            .expect("layer remap configure");
        layer.ack_configure(serial2);
        let buf2 = make_shm_buffer(&shm, &qh, 200, 100, "layer2");
        surface.attach(Some(&buf2), 0, 0);
        surface.commit();
        h.pump();
        assert!(
            h.state
                .seat
                .get_keyboard()
                .and_then(|k| k.current_focus())
                .is_some(),
            "re-mapped exclusive layer surface must regain focus"
        );

        drop((buf1, buf2, layer, surface));
    }

    #[test]
    fn close_managed_view_isolates_closing_view_from_views_and_space() {
        let mut h = Harness::new("close");
        h.state.config.motion = Some(viewport_ipc::event::Motion {
            enabled: Some(true),
            windows_out: Some(viewport_ipc::event::MotionCategory {
                style: Some("fade".to_owned()),
                duration: Some(300.0),
                ..Default::default()
            }),
            ..Default::default()
        });
        let (id, surface, xdg_surface, toplevel, buffer) = h.create_and_map(100, 80, "close");
        assert!(h.state.views.get(id).is_some());
        assert_eq!(h.state.space.elements().count(), 1);

        toplevel.destroy();
        h.pump();

        assert!(
            h.state.views.get(id).is_none(),
            "closing view must leave views immediately"
        );
        assert_eq!(
            h.state.space.elements().count(),
            0,
            "closing view must leave space immediately"
        );
        assert!(h.state.window_capture_geometry(id).is_none());
        assert_eq!(h.state.closing_views.len(), 1);
        assert_eq!(h.state.closing_views[0].id, id);

        h.state.locked = true;
        h.state.expire_ghosts();
        assert!(
            h.state.closing_views.is_empty(),
            "locked expire_ghosts must drop un-snapshotted closing views"
        );

        drop((buffer, xdg_surface, surface));
    }

    /// Turn windowsOut on with a fade long enough that nothing here races the
    /// clock.
    fn fade_motion(h: &mut Harness) {
        h.state.config.motion = Some(viewport_ipc::event::Motion {
            enabled: Some(true),
            windows_out: Some(viewport_ipc::event::MotionCategory {
                style: Some("fade".to_owned()),
                duration: Some(300.0),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    /// Both fade queues are drained only from the render path, and the
    /// backends return before it while the screens are blanked — so going dark
    /// has to let them go itself, or a close queued before the blank keeps its
    /// dead `Window` and a kept frame keeps its read-back buffers for as long
    /// as the desk stays dark.
    #[test]
    fn a_blank_releases_kept_frames_and_queued_closes() {
        let mut h = Harness::new("blank-drop");
        h.state.config.motion = Some(viewport_ipc::event::Motion {
            enabled: Some(true),
            windows_out: Some(viewport_ipc::event::MotionCategory {
                style: Some("fade".to_owned()),
                duration: Some(300.0),
                ..Default::default()
            }),
            ..Default::default()
        });
        let motion = crate::ghost::GhostMotion::default();
        h.state.ghosts.push(crate::ghost::Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        ));
        let (id, surface, xdg_surface, toplevel, buffer) = h.create_and_map(100, 80, "blank-drop");
        toplevel.destroy();
        h.pump();
        assert_eq!(h.state.closing_views.len(), 1);
        assert_eq!(h.state.closing_views[0].id, id);
        assert_eq!(h.state.ghosts.len(), 1);

        // The frames are owed a fade nobody can see, so they are dropped
        // rather than held; nothing else about the view comes back.
        h.state.drop_fade_frames();
        assert!(
            h.state.closing_views.is_empty(),
            "a blank must not keep a queued close and its window"
        );
        assert!(
            h.state.ghosts.is_empty(),
            "a blank must not keep a fade buffer nothing can draw"
        );
        assert!(h.state.views.get(id).is_none());

        drop((buffer, xdg_surface, surface));
    }

    /// The gate the blank path and the close path share: only a fade somebody
    /// can see is worth queueing a close for.
    #[test]
    fn only_a_visible_fade_is_worth_queueing() {
        let motion = crate::ghost::GhostMotion::default();
        assert!(fade_visible(false, false, motion));
        assert!(
            !fade_visible(true, false, motion),
            "a locked session draws nothing through the lock"
        );
        assert!(
            !fade_visible(false, true, motion),
            "a blanked screen draws nothing, and no frame would ever take the snapshot"
        );
        assert!(
            !fade_visible(
                false,
                false,
                crate::ghost::GhostMotion {
                    duration: Duration::ZERO,
                    ..motion
                }
            ),
            "motion off is the instant removal it asks for"
        );
    }

    /// A burst of closes must not pin an unbounded number of kept frames. The
    /// list is trimmed oldest-first, which is the closest to the end of its
    /// fade, so the newest close — the one whose fade just started — is the one
    /// that stays.
    #[test]
    fn a_burst_of_closes_keeps_only_the_newest_frames() {
        let mut h = Harness::new("ghost-budget");
        let motion = crate::ghost::GhostMotion::default();
        let mut ids = Vec::new();
        for _ in 0..crate::ghost::GHOST_MAX + 4 {
            let ghost = crate::ghost::Ghost::new(
                &[0; 4],
                (1, 1).into(),
                (0.0, 0.0).into(),
                (1, 1).into(),
                motion,
                0.0,
            );
            ids.push(ghost.id.clone());
            h.state.ghosts.push(ghost);
            h.state.trim_ghosts();
        }
        assert_eq!(
            h.state.ghosts.len(),
            crate::ghost::GHOST_MAX,
            "the kept frames are capped"
        );
        let kept: Vec<_> = h
            .state
            .ghosts
            .iter()
            .map(|ghost| ghost.id.clone())
            .collect();
        assert_eq!(
            kept,
            ids[4..].to_vec(),
            "the oldest closes went first, the newest is kept"
        );
    }

    /// The queue that feeds the ghosts is bounded by the same budget, and
    /// `defer_close_for_fade` is where the bound is applied: each entry holds
    /// a `Window` clone pinning its dead surface and buffers, and the queue
    /// drains two photographs a pass, so an unbounded queue held that memory
    /// hostage past the cap on the kept frames. The newest close stays, the
    /// way the newest ghost does — a single close still fades.
    ///
    /// Two axes. The count cap goes through real closes: GHOST_MAX+4 mapped
    /// windows closing one by one leave the queue at the cap, oldest gone
    /// first, so the eligibility gate stays in the loop for the axis a
    /// client can actually reach. The byte cap cannot be reached that way —
    /// a 64 MiB box cannot be laid out on the unit output — so it forges
    /// entries at the figure `trim_closing_views` reads and trims directly.
    #[test]
    fn a_burst_of_closes_bounds_the_queue_that_feeds_them() {
        let mut h = Harness::new("closing-bound");
        fade_motion(&mut h);
        let mut clients = Vec::new();
        let mut ids = Vec::new();
        for n in 0..crate::ghost::GHOST_MAX + 4 {
            // `create_and_map` already lays the window out at its buffer
            // size (100x80, a positive box), which is all eligibility needs.
            let (id, surface, xdg_surface, toplevel, buffer) =
                h.create_and_map(100, 80, &format!("closing-bound-{n}"));
            clients.push((surface, xdg_surface, toplevel, buffer));
            ids.push(id);
        }
        for (_, _, toplevel, _) in &clients {
            toplevel.destroy();
        }
        h.pump();

        assert_eq!(
            h.state.closing_views.len(),
            crate::ghost::GHOST_MAX,
            "the closing queue is capped at the ghost count"
        );
        let queued: Vec<u32> = h.state.closing_views.iter().map(|c| c.id).collect();
        assert_eq!(
            queued,
            ids[4..].to_vec(),
            "the oldest queued closes went first, the newest is kept"
        );
        drop(clients);

        // The byte axis: the budget is on the picture each entry will pin
        // (its box at four bytes a pixel), so two entries whose boxes exceed
        // it keep only the newest — the same accounting `Ghost::bytes` uses
        // for the kept frames.
        let mut h = Harness::new("closing-bytes");
        fade_motion(&mut h);
        let (id, surface, xdg_surface, toplevel, buffer) =
            h.create_and_map(100, 80, "closing-bytes");
        let window = h.state.views.get(id).expect("view").window.clone();
        drop((surface, xdg_surface, toplevel, buffer));

        let entry = |id: u32, gb: usize| ClosingView {
            id,
            window: window.clone(),
            box_: viewport_ipc::geometry::Box {
                x: 0,
                y: 0,
                width: 200,
                height: 150,
            },
            capture_allowed: true,
            queued_at: std::time::Instant::now(),
            bytes: gb << 30,
        };
        h.state.closing_views.push(entry(id, 40));
        h.state.trim_closing_views();
        assert_eq!(
            h.state.closing_views.len(),
            1,
            "a single over-budget close is kept: it is the newest"
        );
        h.state.closing_views.push(entry(id + 1, 40));
        h.state.trim_closing_views();
        assert_eq!(
            h.state.closing_views.len(),
            1,
            "the older over-budget close went: the queue stays inside the \
             byte budget the ghosts are bounded by"
        );
        assert_eq!(
            h.state.closing_views[0].id,
            id + 1,
            "the newest queued close is the one kept"
        );
    }

    /// A close the compositor could not have photographed keeps nothing.
    ///
    /// `close_fade_eligible` is what decides this, and the log line the
    /// integration suite watches only says a fade followed, so none of the
    /// three refusals was pinned: a minimized window is off the desk, a hidden
    /// one the shell has taken off it, and a window whose rule forbids capture
    /// must not have its pixels kept either way. Each closes the same way — the
    /// view leaves `views` and `space` at once — and leaves `closing_views`
    /// empty for the render pass that follows. The last window is the control:
    /// same harness and same close, only not hidden, and it does queue a
    /// snapshot — so the assertions cannot pass because closes stopped reaching
    /// the queue at all.
    #[test]
    fn a_close_nobody_could_have_photographed_queues_no_snapshot() {
        let mut h = Harness::new("gate");
        fade_motion(&mut h);

        let (minimized, min_surface, min_xdg, min_toplevel, min_buffer) =
            h.create_and_map(100, 80, "gate-minimized");
        h.state
            .handle_request(viewport_ipc::Request::ViewMinimized {
                id: minimized,
                minimized: true,
            });
        min_toplevel.destroy();
        h.pump();
        assert!(
            h.state.views.get(minimized).is_none(),
            "a minimized window still closes"
        );
        assert!(
            h.state.closing_views.is_empty(),
            "a minimized close queued a snapshot"
        );

        let (hidden, hidden_surface, hidden_xdg, hidden_toplevel, hidden_buffer) =
            h.create_and_map(100, 80, "gate-hidden");
        h.state.handle_request(viewport_ipc::Request::ViewVisible {
            id: hidden,
            visible: false,
        });
        hidden_toplevel.destroy();
        h.pump();
        assert!(
            h.state.views.get(hidden).is_none(),
            "a hidden window still closes"
        );
        assert!(
            h.state.closing_views.is_empty(),
            "a close of a window the shell had hidden queued a snapshot"
        );

        let (denied, denied_surface, denied_xdg, denied_toplevel, denied_buffer) =
            h.create_and_map(100, 80, "gate-capture");
        h.state.handle_request(viewport_ipc::Request::ViewCapture {
            id: denied,
            capture: false,
        });
        denied_toplevel.destroy();
        h.pump();
        assert!(
            h.state.views.get(denied).is_none(),
            "a capture-denied window still closes"
        );
        assert!(
            h.state.closing_views.is_empty(),
            "a close of a window whose rule forbids capture queued a snapshot"
        );

        let (shown, shown_surface, shown_xdg, shown_toplevel, shown_buffer) =
            h.create_and_map(100, 80, "gate-control");
        shown_toplevel.destroy();
        h.pump();
        assert_eq!(
            h.state.closing_views.len(),
            1,
            "the control close must queue a snapshot, or the refusals above prove nothing"
        );
        assert_eq!(h.state.closing_views[0].id, shown);

        drop((
            min_surface,
            min_xdg,
            min_buffer,
            hidden_surface,
            hidden_xdg,
            hidden_buffer,
            denied_surface,
            denied_xdg,
            denied_buffer,
            shown_surface,
            shown_xdg,
            shown_buffer,
        ));
    }

    /// Two windows closing in one frame each queue their own snapshot.
    ///
    /// `snapshot_closing_views` drains the queue with one `mem::take` and then
    /// loops, so a second close must not replace the first — a queue that holds
    /// only the last window closed would fade one of them and drop the other
    /// without a frame ever being kept for it.
    #[test]
    fn two_closes_in_one_frame_both_queue_a_snapshot() {
        let mut h = Harness::new("two-close");
        fade_motion(&mut h);
        let (left, left_surface, left_xdg, left_toplevel, left_buffer) =
            h.create_and_map(100, 80, "two-left");
        let (right, right_surface, right_xdg, right_toplevel, right_buffer) =
            h.create_and_map(120, 90, "two-right");
        assert_eq!(h.state.space.elements().count(), 2);

        left_toplevel.destroy();
        right_toplevel.destroy();
        h.pump();

        assert_eq!(h.state.space.elements().count(), 0);
        assert!(h.state.views.get(left).is_none() && h.state.views.get(right).is_none());
        let mut queued: Vec<u32> = h
            .state
            .closing_views
            .iter()
            .map(|closing| closing.id)
            .collect();
        queued.sort_unstable();
        let mut want = vec![left, right];
        want.sort_unstable();
        assert_eq!(
            queued, want,
            "both closes in one frame must queue a snapshot"
        );

        // And neither is expired before its fade: they queued together.
        h.state.expire_ghosts();
        assert_eq!(
            h.state.closing_views.len(),
            2,
            "a fresh close must not expire before its fade"
        );

        drop((
            left_surface,
            left_xdg,
            left_buffer,
            right_surface,
            right_xdg,
            right_buffer,
        ));
    }

    #[test]
    fn window_capture_geometry_rejects_minimized_view() {
        let mut h = Harness::new("capture");
        let (id, surface, xdg_surface, toplevel, buffer) = h.create_and_map(100, 80, "capture");
        assert_eq!(
            h.state.window_capture_geometry(id).map(|g| g.size),
            Some((100, 80).into())
        );
        assert!(h
            .state
            .capture_target_servable(&crate::state::CaptureTarget::Window(id)));

        assert!(crate::apply::set_view_minimized(&mut h.state, id, true));
        assert!(h.state.window_capture_geometry(id).is_none());
        assert!(!h
            .state
            .capture_target_servable(&crate::state::CaptureTarget::Window(id)));

        drop((buffer, toplevel, xdg_surface, surface));
    }

    /// A menu that dies holding the keyboard has to give it back.
    ///
    /// The seat names a surface that no longer exists, and Smithay goes on
    /// naming it: the destroy takes no focus with it, so every keystroke after
    /// it is dropped until something unrelated moves the focus — on a desktop,
    /// a click. The window the menu was opened from is what gets the keys back,
    /// and the second report of the same destroy must not move them again.
    #[test]
    fn popup_destroy_returns_the_keyboard_to_the_window_it_belonged_to() {
        let mut h = Harness::new("popup-focus");
        let (id, client_surface, xdg_surface, toplevel, buffer) =
            h.create_and_map(100, 80, "popup-focus");
        let qh = h.queue.handle();
        let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
        let compositor = h.client.compositor.as_ref().expect("compositor").clone();
        let (popup_client_surface, popup_xdg, popup) = {
            let positioner = wm_base.create_positioner(&qh, ());
            positioner.set_size(40, 40);
            positioner.set_anchor_rect(10, 10, 1, 1);
            let ps = compositor.create_surface(&qh, ());
            let px = wm_base.get_xdg_surface(&ps, &qh, true);
            let popup = px.get_popup(Some(&xdg_surface), &positioner, &qh, ());
            positioner.destroy();
            ps.commit();
            h.pump();
            (ps, px, popup)
        };

        // The menu takes the keyboard, the way a grab does. The compositor
        // deals in server-side surfaces, so the popup the client just made is
        // found through the tree that is registered on the toplevel.
        use smithay::utils::IsAlive as _;
        use smithay::wayland::seat::WaylandFocus as _;
        let root = h
            .state
            .views
            .get(id)
            .and_then(|view| view.window.wl_surface())
            .expect("toplevel surface")
            .into_owned();
        let popup_surface = smithay::desktop::PopupManager::popups_for_surface(&root)
            .last()
            .map(|(popup, _)| popup.wl_surface().clone())
            .expect("the popup is tracked on the toplevel");
        {
            let keyboard = h.state.seat.get_keyboard().expect("keyboard");
            keyboard.set_focus(
                &mut h.state,
                Some(crate::keyboard_focus::KeyboardFocus::Wayland(
                    popup_surface.clone(),
                )),
                smithay::utils::SERIAL_COUNTER.next_serial(),
            );
        }
        h.pump();
        assert!(
            h.state
                .seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .is_some_and(|focus| focus.is_surface(&popup_surface)),
            "the menu holds the keyboard"
        );

        let gone = popup_surface.clone();
        popup.destroy();
        popup_xdg.destroy();
        popup_client_surface.destroy();
        h.pump();
        let after = h.state.seat.get_keyboard().and_then(|k| k.current_focus());
        assert!(
            after
                .as_ref()
                .is_some_and(|focus| focus.is_surface(&root) && focus.alive()),
            "the keyboard must go back to the window the menu came from, not stay on a dead surface"
        );

        // The same destroy reported a second time changes nothing.
        h.state.give_back_popup_keyboard(&gone);
        h.pump();
        let again = h.state.seat.get_keyboard().and_then(|k| k.current_focus());
        assert!(
            again.as_ref().is_some_and(|focus| focus.is_surface(&root)),
            "a second report of the same destroy must not move the keyboard again"
        );

        drop((buffer, toplevel, xdg_surface, client_surface));
    }

    /// A fade still owed its next step arms the pacing timer; a spent one
    /// does not, and neither does an empty desk.
    ///
    /// The timer is the only driver a ghost or ease has on an idle desk: no
    /// client commits, so no flip chain runs to the next vblank, and the
    /// empty pass that ends `udev.rs`'s render is the last frame there is.
    /// `fade_in_flight` answers it from the same two tests `expire_ghosts`
    /// retains on, so a ghost past its duration — still in the list until the
    /// next build drops it — must read as spent, and a queued close past its
    /// motion must not be paced either. The arming half is checked against
    /// the source, because a `ViewportState` timer firing needs an event
    /// loop; the predicate itself is exercised here, where the harness can
    /// build one without a display.
    #[test]
    fn an_in_flight_fade_arms_pacing_and_a_spent_one_does_not() {
        let mut h = Harness::new("fade-pacing");
        fade_motion(&mut h);
        assert!(!h.state.fade_in_flight(), "an empty desk owes no step");
        assert!(!h.state.fade_watch, "and arms nothing for one");

        // A kept ghost mid-fade.
        let motion = crate::ghost::GhostMotion {
            duration: Duration::from_secs(5),
            ..Default::default()
        };
        h.state.ghosts.push(crate::ghost::Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        ));
        assert!(h.state.fade_in_flight(), "a live ghost owes the next step");
        h.state.arm_fade_pacing();
        assert!(h.state.fade_watch, "the step is armed");

        // Spent: past its duration it samples to nothing, which is the same
        // answer expiry gives it — pacing it would redraw an empty desk.
        h.state.ghosts[0].started = std::time::Instant::now() - Duration::from_secs(6);
        assert!(
            !h.state.fade_in_flight(),
            "a spent ghost must stop the pacing, not be re-armed"
        );

        // A queued close inside its motion is owed a step; past it, it is
        // dropped by the next build rather than photographed, so it is not.
        h.state.ghosts.clear();
        h.state.fade_watch = false;
        let (id, surface, xdg_surface, toplevel, buffer) =
            h.create_and_map(100, 80, "fade-pacing-close");
        toplevel.destroy();
        h.pump();
        assert_eq!(h.state.closing_views.len(), 1);
        assert_eq!(h.state.closing_views[0].id, id);
        assert!(h.state.fade_in_flight(), "a queued close owes a step");
        h.state.closing_views[0].queued_at = std::time::Instant::now() - Duration::from_secs(6);
        assert!(
            !h.state.fade_in_flight(),
            "a close past its motion can no longer fade"
        );

        drop((buffer, xdg_surface, surface));
    }

    /// The fade step rides on the frame and is armed only where a frame is
    /// presented — the cursor deadline's contract, for the same reason: the
    /// frame builder also serves screencopies and captures, and arming there
    /// had a screenshot drive the desktop's cursor animation.
    #[test]
    fn a_presented_frame_arms_the_fade_pacing_and_a_built_one_does_not() {
        let render = include_str!("render_frame.rs");
        assert!(
            render.contains("fade_in_flight,"),
            "the builder must carry whether a fade is in flight on the frame"
        );
        assert!(
            !render.contains("arm_fade_pacing"),
            "building a frame must not arm presentation timing — a screencopy builds one too"
        );
        assert!(
            !include_str!("capture.rs").contains("arm_fade_pacing"),
            "a screencopy must not start the desktop's fade pacing"
        );
        assert!(
            include_str!("../render.rs").contains("pub fade_in_flight: bool,"),
            "the flag must ride on the frame, not be applied while it is built"
        );

        let ghost = include_str!("ghost.rs");
        assert!(
            ghost.contains("pub(crate) fn arm_fade_pacing(&mut self)"),
            "the pacing arm lives with the fades it paces"
        );
        let tick = ghost
            .find("pub(crate) fn fade_tick(&mut self)")
            .expect("fade_tick");
        let body = &ghost[tick..];
        let end = body.find("\n    }\n").expect("the end of fade_tick");
        assert!(
            body[..end].contains("self.render_if_needed();"),
            "the tick must build the frame that advances the fade"
        );

        // And the two backends that put a frame on a display are where it is
        // armed, from the flag the frame carried.
        assert!(
            include_str!("../udev.rs").contains("if fade_in_flight {\n                        self.arm_fade_pacing();\n                    }"),
            "the DRM backend presents frames, so it must arm the next fade step"
        );
        assert!(
            include_str!("../winit.rs").contains("if fade_in_flight {\n                        state.arm_fade_pacing();\n                    }"),
            "the nested backend presents frames, so it must arm the next fade step"
        );
    }
}
