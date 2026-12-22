// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};

use smithay::backend::renderer::utils::{
    on_commit_buffer_handler, with_renderer_surface_state, RendererSurfaceState, SurfaceView,
};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_surface::WlSurface};
use smithay::reexports::wayland_server::{Client, Resource as _};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    add_blocker, add_pre_commit_hook, get_parent, is_sync_subsurface, with_states,
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
};
use smithay::wayland::shm::{ShmHandler, ShmState};

use viewport_ipc::Event;

use crate::state::{ClientState, ViewportState};

use super::xdg_shell;

/// A buffer commit seen by the pre-commit hook, before pending state is cleared.
///
/// Smithay's session-lock constructor checks pending and current buffer state,
/// but a commit on a surface with no role yet can leave both empty when the role
/// request arrives. Remembering the commit here lets that constructor enforce
/// `already_constructed` without changing the pinned Smithay source.
#[derive(Default)]
struct CommittedBuffer(AtomicBool);

pub(crate) fn surface_has_committed_buffer(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<CommittedBuffer>()
            .is_some_and(|committed| committed.0.load(Ordering::Acquire))
    })
}

/// Walk `wl_subsurface` parents to the root `WlSurface` (`wl_surface` itself if not a subsurface).
pub(crate) fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

/// Walk both `wl_subsurface` and `xdg_popup` parents to the owning root `WlSurface`.
pub(crate) fn owning_root_surface(surface: &WlSurface) -> WlSurface {
    let mut cur = surface.clone();
    for _ in 0..64 {
        if let Some(parent) = get_parent(&cur) {
            cur = parent;
            continue;
        }
        if smithay::wayland::compositor::get_role(&cur)
            == Some(smithay::wayland::shell::xdg::XDG_POPUP_ROLE)
        {
            let parent = with_states(&cur, |states| {
                states
                    .data_map
                    .get::<smithay::wayland::shell::xdg::XdgPopupSurfaceData>()
                    .and_then(|data| data.lock().ok().and_then(|d| d.parent.clone()))
            });
            if let Some(parent) = parent {
                cur = parent;
                continue;
            }
        }
        break;
    }
    cur
}

/// Whether `view` has positive finite dimensions and its source rect sits
/// inside `state`'s post-transform/post-scale logical buffer bounds.
pub(crate) fn surface_view_is_valid(state: &RendererSurfaceState, view: &SurfaceView) -> bool {
    if view.dst.w <= 0 || view.dst.h <= 0 {
        return false;
    }
    if !(view.src.loc.x.is_finite()
        && view.src.loc.y.is_finite()
        && view.src.size.w.is_finite()
        && view.src.size.h.is_finite())
    {
        return false;
    }
    if view.src.loc.x < 0.0
        || view.src.loc.y < 0.0
        || view.src.size.w <= 0.0
        || view.src.size.h <= 0.0
    {
        return false;
    }
    state.buffer_size().is_some_and(|buffer_size| {
        buffer_size.w > 0
            && buffer_size.h > 0
            && smithay::utils::Rectangle::from_size(buffer_size.to_f64()).contains_rect(view.src)
    })
}

/// Validate committed `wp_viewport` geometry across the surface tree before
/// `on_commit_buffer_handler` populates `RendererSurfaceState`.
///
/// Smithay ignores the `bool` returned by `ensure_viewport_valid`, so an
/// `OutOfBuffer` or `BadSize` commit otherwise installs a live `SurfaceView`
/// until the client disconnects. When a viewport violates protocol bounds,
/// stage `BufferAssignment::Removed` so `on_commit_buffer_handler` resets
/// `RendererSurfaceState` cleanly (`surface_view = None`).
fn sanitize_viewports_before_commit(surface: &WlSurface) {
    if is_sync_subsurface(surface) {
        return;
    }
    smithay::wayland::compositor::with_surface_tree_upward(
        surface,
        (),
        |_, _, _| smithay::wayland::compositor::TraversalAction::DoChildren(()),
        |_, states, _| {
            let mut buffer_removed = false;
            let pending_surface_size = {
                let mut guard = states.cached_state.get::<SurfaceAttributes>();
                let attrs = guard.current();
                match attrs.buffer.as_ref() {
                    Some(BufferAssignment::Removed) => {
                        buffer_removed = true;
                        None
                    }
                    Some(BufferAssignment::NewBuffer(buffer)) => {
                        smithay::backend::renderer::buffer_dimensions(buffer).map(|dims| {
                            dims.to_logical(
                                attrs.buffer_scale,
                                smithay::utils::Transform::from(attrs.buffer_transform),
                            )
                        })
                    }
                    None => states
                        .data_map
                        .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()
                        .and_then(|data| {
                            let state = data.lock().unwrap_or_else(|e| e.into_inner());
                            // No new buffer, but this commit may carry a new
                            // `buffer_scale`/`buffer_transform` (in `attrs`,
                            // already applied). The size the renderer state
                            // remembers is the previous commit's — computed
                            // with the old scale and transform — so reading
                            // `buffer_size()` here validates a viewport
                            // against yesterday's bounds and lets a source
                            // rect the new transform puts out of buffer
                            // through. Recompute from the attached buffer's
                            // own dimensions under the new scale/transform;
                            // the remembered size is only the fallback for
                            // a buffer whose dimensions cannot be asked for.
                            state
                                .buffer()
                                .and_then(|buffer| {
                                    smithay::backend::renderer::buffer_dimensions(buffer)
                                })
                                .map(|dims| {
                                    dims.to_logical(
                                        attrs.buffer_scale,
                                        smithay::utils::Transform::from(attrs.buffer_transform),
                                    )
                                })
                                .or_else(|| state.buffer_size())
                        }),
                }
            };
            if buffer_removed {
                return;
            }
            let Some(surface_size) = pending_surface_size else {
                return;
            };
            let mut valid = surface_size.w > 0 && surface_size.h > 0;
            if valid {
                valid = smithay::wayland::viewporter::ensure_viewport_valid(states, surface_size);
            }
            if valid {
                let mut vp_guard = states
                    .cached_state
                    .get::<smithay::wayland::viewporter::ViewportCachedState>();
                let vp = vp_guard.current();
                if let Some(src) = vp.src {
                    valid &= src.loc.x.is_finite()
                        && src.loc.y.is_finite()
                        && src.size.w.is_finite()
                        && src.size.h.is_finite()
                        && src.loc.x >= 0.0
                        && src.loc.y >= 0.0
                        && src.size.w > 0.0
                        && src.size.h > 0.0;
                    if vp.dst.is_none() {
                        valid &= src.size.w.fract() == 0.0 && src.size.h.fract() == 0.0;
                    }
                }
                if let Some(dst) = vp.dst {
                    valid &= dst.w > 0 && dst.h > 0;
                }
            }
            if !valid {
                let mut guard = states.cached_state.get::<SurfaceAttributes>();
                guard.current().buffer = Some(BufferAssignment::Removed);
            }
        },
        |_, _, _| true,
    );
}

impl CompositorHandler for ViewportState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        // Reached through protocol dispatch, where a client with neither
        // kind of data could not have sent anything to arrive here. The one
        // path that can fire without a live client — the dmabuf blocker's
        // timer below — goes through `try_client_compositor_state` instead.
        self.try_client_compositor_state(client)
            .expect("a client with neither this compositor's data nor Xwayland's")
    }

    /// Hold a commit back until the client's drawing has actually finished.
    ///
    /// A client hands over a buffer its GPU may still be writing into. The
    /// kernel's implicit fences cover that for a GL client, but a Vulkan one
    /// attaches no implicit fence and nvidia's driver has never had them at
    /// all — so the compositor samples a half-drawn frame and the window shows
    /// torn or stale contents for one frame at a time.
    ///
    /// linux-drm-syncobj-v1 replaces the guess: the client names a timeline
    /// point that signals when the buffer is ready. That point becomes a
    /// blocker on the commit, and the commit is applied when it fires. A
    /// client that does not use the protocol falls back to the dmabuf's own
    /// fence, which is the implicit path this never had either.
    fn new_surface(&mut self, surface: &WlSurface) {
        with_states(surface, |states| {
            states
                .data_map
                .insert_if_missing_threadsafe(CommittedBuffer::default);
        });
        add_pre_commit_hook::<Self, _>(surface, move |state, _dh, surface| {
            // The committing surface is where a fifo or commit-timing request
            // can be noticed without walking every surface tree on the desk:
            // this hook is installed at surface creation, before the
            // protocols' own hooks and before a commit can block, so a first
            // commit-timing deadline is seen even when that commit blocks.
            // A popup commit is noticed here too — the only thing that can
            // change a popup fade's tree or offsets.
            state.note_barrier_request(surface);
            state.note_popup_commit(surface);
            if state.barrier_activity() {
                state.arm_barrier_tick();
            }
            let mut acquire = None;
            // This commit replaces the attached buffer with something no
            // dmabuf fence describes: a fresh SHM buffer, or a null buffer
            // unmapping the surface. Distinguished from `buffer == None`
            // below, where the previous buffer (and any point carried for
            // it) is still the one on screen.
            let mut replaced_without_dmabuf = false;
            let dmabuf = with_states(surface, |states| {
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                if matches!(
                    attributes.pending().buffer.as_ref(),
                    Some(BufferAssignment::NewBuffer(_))
                ) {
                    states
                        .data_map
                        .get_or_insert_threadsafe(CommittedBuffer::default)
                        .0
                        .store(true, Ordering::Release);
                }
                acquire.clone_from(
                    &states
                        .cached_state
                        .get::<smithay::wayland::drm_syncobj::DrmSyncobjCachedState>()
                        .pending()
                        .acquire_point,
                );
                match attributes.pending().buffer.as_ref() {
                    Some(BufferAssignment::NewBuffer(buffer)) => {
                        let dmabuf = smithay::wayland::dmabuf::get_dmabuf(buffer).cloned().ok();
                        if dmabuf.is_none() {
                            replaced_without_dmabuf = true;
                        }
                        dmabuf
                    }
                    Some(BufferAssignment::Removed) => {
                        replaced_without_dmabuf = true;
                        None
                    }
                    None => None,
                }
            });
            // Shared memory is written by the CPU and is finished by the time
            // the commit arrives, and a null buffer unmaps the surface: there
            // is nothing to wait for, and neither is described by the point
            // an earlier dmabuf commit carried for this surface. Left in
            // place, that stale point held capture back behind work this
            // surface no longer has on screen, until the surface died. A
            // commit carrying no buffer assignment keeps the previous
            // buffer and its point, and is left untouched here.
            let Some(dmabuf) = dmabuf else {
                if replaced_without_dmabuf {
                    state.carried_acquire_points.remove(&surface.id());
                }
                return;
            };
            let Some(client) = surface.client() else {
                return;
            };

            // An explicit acquire point is only blocked on while capture may
            // CPU-wait on the renderer. Otherwise it is carried: the renderer
            // waits on it GPU-side when it imports the buffer, and the DRM
            // commit hands it to KMS as IN_FENCE_FD, so the GPU waits and this
            // thread does not. Carried points are recorded on the state so a
            // capture request that arrives after the fence was already queued
            // can hold capture back: letting a capture readback wait behind
            // that fence would freeze input and every output until the client
            // caught up, which is the whole reason the blocker exists.
            if let Some(acquire) = acquire {
                if state.capture_wants_fences_blocked() {
                    // Something is waiting on pixels: keep the client fence
                    // out of the renderer's shared queue exactly as before.
                    if let Ok((blocker, source)) = acquire.generate_blocker() {
                        let client = client.clone();
                        let inserted =
                            state.loop_handle.insert_source(source, move |_, _, state| {
                                let Some(compositor_state) =
                                    state.try_client_compositor_state(&client)
                                else {
                                    tracing::debug!(
                                        "an explicit acquire fence fired for a client that has gone"
                                    );
                                    return Ok(());
                                };
                                let dh = state.display_handle.clone();
                                compositor_state.blocker_cleared(state, &dh);
                                Ok(())
                            });
                        if inserted.is_ok() {
                            add_blocker(surface, blocker);
                            return;
                        }
                    }
                    // No blocker could be armed; fall through to the buffer's
                    // own fence rather than committing unsynchronised.
                } else {
                    // Keyed by surface, and replaced each commit: a fast client
                    // cannot grow this map, and the newest point on a timeline
                    // subsumes the older ones. It is still bounded, because a
                    // client can commit many surfaces at once. Making room is
                    // `insert_carried_acquire_point`'s job: it trims only
                    // ahead of a key that grows the map, and gives up a
                    // signalled point before a live one.
                    insert_carried_acquire_point(
                        &mut state.carried_acquire_points,
                        MAX_CARRIED_ACQUIRE_POINTS,
                        surface.id(),
                        acquire,
                        |point| {
                            matches!(
                                point.timeline().query_signalled_point(),
                                Ok(latest) if latest >= point.point()
                            )
                        },
                    );
                    return;
                }
            }

            // No explicit point, so the buffer's own fence — which is what a
            // GL client relies on and what was missing here entirely. This
            // commit supersedes whatever an earlier commit carried for this
            // surface: the readiness of the buffer now going on screen is
            // the dmabuf fence blocked on below, not that older point, so
            // the carried entry goes rather than holding capture back
            // behind work it no longer describes until the surface dies.
            // (The blocked-explicit path above returns without reaching
            // here; its commit is held until its point signals, which
            // subsumes the carried one on the same timeline.)
            state.carried_acquire_points.remove(&surface.id());
            if let Ok((blocker, source)) =
                dmabuf.generate_blocker(smithay::reexports::calloop::Interest::READ)
            {
                let inserted = state.loop_handle.insert_source(source, move |_, _, state| {
                    // The client may have disconnected between its commit
                    // and this fence firing. Its surfaces died with it, so
                    // there is no commit left to release — and panicking
                    // here would take the whole session down through
                    // calloop for a client that is already gone.
                    let Some(compositor_state) = state.try_client_compositor_state(&client) else {
                        tracing::debug!("a dmabuf fence fired for a client that has gone");
                        return Ok(());
                    };
                    let dh = state.display_handle.clone();
                    compositor_state.blocker_cleared(state, &dh);
                    Ok(())
                });
                if inserted.is_ok() {
                    add_blocker(surface, blocker);
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        // Timed as a whole, including `on_commit_buffer_handler`, because the
        // question this answers is what one commit costs — not what one part
        // of it costs. Two clock reads per commit, and only when the counters
        // are on. See `FrameLog::commit_nanos`.
        let started = self
            .udev
            .as_ref()
            .and_then(|udev| udev.frame_log.as_ref())
            .map(|_| std::time::Instant::now());

        self.commit_inner(surface);

        if let Some(started) = started {
            let spent = started.elapsed().as_nanos() as u64;
            if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
                log.commits += 1;
                log.commit_nanos += spent;
            }
        }
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        // A destroyed surface can never commit again, so its carried acquire
        // point can no longer describe work a future capture will wait behind
        // in this compositor. Leaving it was a permanent wedge: the timeline
        // may never signal, and no later commit can replace the entry.
        self.carried_acquire_points.remove(&surface.id());

        // State that holds a `WlSurface` handle must let a dead surface go
        // here rather than waiting for a lazy prune: a held surface keeps its
        // last committed shm buffer and the whole pool behind it mapped, and
        // a dead surface can send neither `uninhibit` nor another hint to
        // replace the entry.
        if self.idle_inhibitors.iter().any(|(held, _)| held == surface) {
            self.idle_inhibitors.retain(|(held, _)| held != surface);
            self.refresh_idle_inhibit();
        }
        if let Some((hinted, _)) = self.cursor_position_hint.as_ref() {
            if hinted == surface
                || (smithay::utils::IsAlive::alive(hinted)
                    && owning_root_surface(hinted) == *surface)
            {
                self.cursor_position_hint = None;
            }
        }
        if let Some(rem) = self.remembered_confinement.as_ref() {
            if rem.surface == *surface
                || (smithay::utils::IsAlive::alive(&rem.surface)
                    && owning_root_surface(&rem.surface) == *surface)
            {
                self.remembered_confinement = None;
            }
        }

        let was_pointer_focus = self
            .seat
            .get_pointer()
            .and_then(|pointer| pointer.current_focus())
            .as_ref()
            == Some(surface);
        crate::layer::clear_owner(surface);
        crate::layer::clear_popup(surface);
        // An X11 window whose `wl_surface` dies is gone, whether or not Xwayland
        // also sends an unmap or destroy for it — and those two were the only
        // paths that closed its view, so a surface death on its own left the
        // registry and the `Space` holding a window nobody could reach. Only
        // the view's own root surface counts: a subsurface dying is not its
        // window dying. XDG toplevels are closed by `toplevel_destroyed` and
        // are untouched here.
        let x11_window = self
            .views
            .find_by_surface(surface)
            .and_then(|view| view.window.x11_surface().cloned())
            .filter(|window| window.wl_surface().as_ref() == Some(surface))
            .or_else(|| {
                self.space
                    .elements()
                    .find(|element| {
                        element
                            .x11_surface()
                            .and_then(|window| window.wl_surface())
                            .as_ref()
                            == Some(surface)
                    })
                    .and_then(|element| element.x11_surface().cloned())
            });
        if let Some(window) = x11_window {
            self.close_x11_window(&window);
        }
        if was_pointer_focus {
            let _ = self.refresh_pointer_focus();
        }
    }
}

impl ViewportState {
    /// [`CompositorHandler::client_compositor_state`] for a client that may
    /// already be gone.
    ///
    /// A dmabuf blocker is armed at pre-commit and fires when the buffer's
    /// fence signals, which can be after the client has disconnected. There
    /// is then no commit of theirs left to release, and nothing to tell.
    fn try_client_compositor_state<'a>(
        &self,
        client: &'a Client,
    ) -> Option<&'a CompositorClientState> {
        // Xwayland's own connection is inserted by Smithay with its own data
        // type, not this compositor's. Assuming otherwise aborts the whole
        // session the moment Xwayland connects, which is at startup.
        if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return Some(&state.compositor_state);
        }
        client
            .get_data::<ClientState>()
            .map(|state| &state.compositor_state)
    }

    /// The body of [`CompositorHandler::commit`], split out only so the whole
    /// of it can be timed from one place.
    fn commit_inner(&mut self, surface: &WlSurface) {
        sanitize_viewports_before_commit(surface);
        on_commit_buffer_handler::<Self>(surface);

        // Every commit rather than only this surface's: a text-input's
        // `enable` takes effect on *its own* commit, not the window's, and
        // there is no cheaper way to notice one than a check this is already
        // cheap enough to make unconditionally. See `sync_osk_wanted`'s own
        // doc comment in `input.rs`.
        self.sync_osk_wanted();

        if !is_sync_subsurface(surface) {
            let root = root_surface(surface);
            if let Some(view) = self.views.find_by_surface(&root) {
                view.window.on_commit();
            }
        }

        // The wallpaper terminal, before the window path: it is not a window,
        // and every path below would either ignore it or half-adopt it.
        if self.background_commit(surface) {
            return;
        }

        // Before everything else that looks at a commit: the shell's buffer is
        // taken here, and none of the rest applies to it — it is not a window,
        // not a layer surface and not a lock screen.
        if self.shell_client_commit(surface) {
            // Both clocks, as for any other client: the shell is invited to
            // draw by the same frame callbacks, and it is as entitled to a
            // fifo barrier as anything else that paints.
            self.arm_frame_clock();
            self.arm_barrier_tick();
            return;
        }

        let unmapped_toplevel = self.unmap_if_buffer_removed(surface);
        xdg_shell::handle_commit(self, surface, unmapped_toplevel);
        // `wp_content_type_v1` and `xdg_toplevel_icon_v1` change on a commit
        // rather than immediately on request dispatch.
        self.notify_content_change(surface);
        self.sync_committed_icon(surface);
        // Whether the client has now taken the fullscreen state. An ack
        // arrives with a commit rather than with a request, and auto-HDR reads
        // the acknowledged state (`View::is_fullscreen`): this is the only
        // place that change is visible.
        self.notice_fullscreen_commit(surface);
        // A layer surface has no size until it is arranged, and will not
        // paint until it has been configured. `layer_commit` answers whether
        // the surface is the buffered layer root: a layer map's TOPLEVEL
        // lookup can only ever match that surface, and a root that just
        // unmapped must not be handed the keyboard back. So a popup or
        // subsurface commit does not need the scan behind
        // `focus_layer_if_exclusive`.
        if self.layer_commit(surface) {
            self.focus_layer_if_exclusive(surface);
        }
        self.focus_lock_surface(surface);

        self.announce_if_newly_mapped(surface);
        // Mapping, unmapping or presenting a buffer can change whether an
        // idle inhibitor on this surface counts (docs/protocols.md § Idle).
        if self.idle_inhibitors.iter().any(|(held, _)| held == surface) {
            self.refresh_idle_inhibit();
        }
        self.trace_size_mismatch(surface);

        // A client painted. Rendering is driven by vblank and vblank stops
        // when nothing is submitted, so with a still screen there is nothing
        // to carry this to an output — the window would update only when
        // something unrelated caused a frame.
        //
        // Only the screens this surface is actually on: a client painting at
        // 120Hz on one monitor had the other attempting a frame per commit for
        // nothing.
        self.mark_dirty_for_surface(surface);
        // Measurement only: a render that finds nothing to draw after this has
        // lost something a client just painted. See `empty_after_commit`.
        if let Some(udev) = self.udev.as_mut() {
            udev.committed_since_flip = true;
            // The first since the last flip starts the clock; a second one
            // before anything drew has been waiting since the first.
            udev.first_commit_at
                .get_or_insert_with(std::time::Instant::now);
        }
        // Whether or not it painted, this client is awake, so keep the
        // invitations going. A commit that carried no damage is often exactly
        // a client acknowledging a configure and waiting to be told when to
        // draw.
        self.arm_frame_clock();

        // If this commit set a fifo barrier or a commit timer, the *next* one
        // is going to block, and a blocked commit makes no damage to draw. The
        // clock that releases it starts here rather than at the next frame,
        // because there may not be a next frame.
        self.arm_barrier_tick();
    }
}

impl ViewportState {
    /// Say when what a client painted is not the size it was asked for.
    ///
    /// A window drawn at a size other than its rectangle is either scaled or
    /// cropped depending on where it is drawn, and both look like a
    /// compositor bug from the outside. Only on a change, because a client
    /// that ignores a configure would otherwise say so sixty times a second.
    fn trace_size_mismatch(&mut self, surface: &WlSurface) {
        let Some(view) = self.views.find_by_surface(surface) else {
            return;
        };
        let Some(configured) = view.configured else {
            return;
        };
        let id = view.id;
        let scale = view.scale;
        let Some(size) = with_renderer_surface_state(surface, |state| state.surface_size()) else {
            return;
        };
        let Some(size) = size else {
            return;
        };
        if (size.w, size.h) == configured {
            return;
        }
        let Some(view) = self.views.find_by_surface_mut(surface) else {
            return;
        };
        if view.last_mismatch == Some((size.w, size.h)) {
            return;
        }
        view.last_mismatch = Some((size.w, size.h));
        tracing::debug!(
            "view {id}: painted {}x{} for a rectangle of {}x{} (scale {scale})",
            size.w,
            size.h,
            configured.0,
            configured.1
        );
    }

    /// Sync `xdg_toplevel_icon_v1` only once the client commits it.
    fn sync_committed_icon(&mut self, surface: &WlSurface) {
        let icon = with_states(surface, |states| {
            if !states
                .cached_state
                .has::<smithay::wayland::xdg_toplevel_icon::ToplevelIconCachedState>()
            {
                return None;
            }
            states
                .cached_state
                .get::<smithay::wayland::xdg_toplevel_icon::ToplevelIconCachedState>()
                .current()
                .icon_name()
                .map(str::to_owned)
        });
        let Some(view) = self.views.find_by_surface_mut(surface) else {
            return;
        };
        if view.icon == icon {
            return;
        }
        let id = view.id;
        view.icon = icon.clone();
        tracing::debug!("view {id}: icon {icon:?}");
        self.notify_props(surface);
    }

    /// Tell the shell about a window the moment its client first paints.
    ///
    /// Unmap a previously mapped XDG toplevel when its root surface commits a
    /// null buffer, keeping its `View` slot intact so a subsequent unbuffered
    /// initial commit gets a fresh configure and re-maps cleanly. Returns true
    /// when a mapped toplevel unmapped on this commit so `xdg_shell` does not
    /// fire a premature initial configure during the unmap commit itself.
    pub(crate) fn unmap_if_buffer_removed(&mut self, surface: &WlSurface) -> bool {
        let has_buffer =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        if has_buffer {
            return false;
        }

        if let Some(view) = self.views.find_by_surface(surface) {
            if view.mapped && view.window.toplevel().is_some() {
                let id = view.id;
                self.unmap_managed_view(id);
                return true;
            }
            return false;
        }

        let pointer_on_surface = self
            .seat
            .get_pointer()
            .and_then(|pointer| pointer.current_focus())
            .as_ref()
            == Some(surface);
        if pointer_on_surface {
            let _ = self.refresh_pointer_focus();
        }
        false
    }

    /// Announcing at `new_toplevel` would be too early: the window has no
    /// title, no app_id and no size yet, and the shell would place an empty
    /// rectangle and then have to be told all three again.
    ///
    /// Reached from every commit a surface makes, and from `surface_associated`
    /// for an X11 window whose surface has just been paired with it. The second
    /// exists because a commit can arrive before the pairing does: Xwayland's
    /// news of a window comes over the X11 connection and the surface it paints
    /// into over the Wayland one, so a client that maps and paints in one go —
    /// SDL does, and Steam's self-updater is an SDL window — can have its first
    /// buffer committed while the pairing is still in flight, leaving that
    /// commit with no window to attribute it to. Nothing is lost by it, since
    /// the buffer is on the surface, but a client with nothing left to draw
    /// never commits again — so the check that commit would have run is run
    /// once more when the pairing lands.
    pub(crate) fn announce_if_newly_mapped(&mut self, surface: &WlSurface) {
        let Some(view) = self.views.find_by_surface(surface) else {
            return;
        };
        if view.mapped {
            return;
        }

        let has_buffer =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        if !has_buffer {
            return;
        }

        let output = self.output_for_new_view();
        // Before the mutable borrow below, because working out whose dialog
        // this is means looking at the other views.
        let parent = self
            .views
            .find_by_surface(surface)
            .and_then(|view| self.views.parent_id_of(view));
        let ancestors = self
            .views
            .find_by_surface(surface)
            .map(|view| self.views.ancestor_ids_of(view))
            .unwrap_or_default();
        let (capture_allowed, app_id, title, tonemap) = self
            .views
            .find_by_surface(surface)
            .map(|view| {
                let app_id = view.app_id();
                let title = view.title();
                let allowed = crate::config::initially_allows_capture(
                    self.config.rules.as_ref(),
                    &app_id,
                    &title,
                    view.tag.as_deref(),
                );
                // The per-window tone-mapping rule, resolved here with the
                // others because this is map time: the facts the rules match
                // on are settled, and it only has to be worked out once.
                let tonemap = match crate::config::rule_text(
                    self.config.rules.as_ref(),
                    "tonemap",
                    &app_id,
                    &title,
                    view.tag.as_deref(),
                ) {
                    Some(name) => crate::config::tonemap_mode(name),
                    None => None,
                };
                (allowed, app_id, title, tonemap)
            })
            .unwrap_or_else(|| (true, String::new(), String::new(), None));
        let Some(view) = self.views.find_by_surface_mut(surface) else {
            return;
        };
        view.mapped = true;
        if !view.capture_resolved {
            view.capture_allowed = capture_allowed;
        }
        // The tone-mapping rule rides on the surface, not the view: the
        // renderer is what applies it, and the renderer only ever sees
        // surfaces — it reads this at import and stamps it on the texture,
        // the same way the colour description travels. Absent leaves the
        // surface unstamped, which the import takes as Hyprland's default,
        // `on`.
        if let Some(mode) = tonemap {
            smithay::wayland::compositor::with_states(surface, |states| {
                states
                    .data_map
                    .insert_if_missing_threadsafe(viewport_vulkan::color::SurfaceTonemap::default);
                if let Some(held) = states
                    .data_map
                    .get::<viewport_vulkan::color::SurfaceTonemap>()
                {
                    if let Ok(mut held) = held.0.lock() {
                        *held = Some(mode);
                    }
                }
            });
        }
        tracing::debug!(
            "view {}: initial capture policy is {capture_allowed} for app_id {app_id:?}, title {title:?}",
            view.id
        );
        // What the client asked for before it had anywhere to be told about.
        // Read here rather than trusted from the earlier request, because an
        // X11 window never made a request at all — it carries the state as a
        // property and nothing calls into the compositor about it.
        let fullscreen = view.wants_fullscreen();
        let maximized = view.wants_maximized();
        if view.window.x11_surface().is_some_and(|x11| x11.is_hidden()) {
            view.minimized = true;
        }
        let minimized = view.minimized;
        let added = view.added(output, false, parent, ancestors);

        // What the client actually handed over. Whether a window is opaque is
        // a property of its buffer format, and guessing at that is what the
        // last two attempts at "the window is transparent" did.
        let kind = with_renderer_surface_state(surface, |state| {
            let Some(buffer) = state.buffer() else {
                return "no buffer".to_owned();
            };
            if let Ok(dmabuf) = smithay::wayland::dmabuf::get_dmabuf(buffer) {
                use smithay::backend::allocator::Buffer as _;
                let format = dmabuf.format();
                return format!("dmabuf {:?} modifier {:?}", format.code, format.modifier);
            }
            match smithay::wayland::shm::with_buffer_contents(buffer, |_, _, data| data.format) {
                Ok(format) => format!("shm {format:?}"),
                Err(e) => format!("neither dmabuf nor shm: {e:?}"),
            }
        })
        .unwrap_or_else(|| "no surface state".to_owned());
        tracing::info!("view {}: {kind}", added.id);

        let id = added.id;
        let (title, app_id) = (added.title.clone(), added.app_id.clone());
        self.notify(&Event::ViewAdded(added));

        // After the announcement, never before: this is the same command the
        // runtime path sends, and it only means anything once the shell has a
        // window to apply it to.
        if fullscreen {
            // And the window covers its output from the first frame. An X11
            // client that asked before it mapped got the state but no resize —
            // `view_layout` will not configure it while it is fullscreen. See
            // `crate::apply::configure_x11_fullscreen`.
            crate::apply::configure_x11_fullscreen(self, id);
            self.notify_fullscreen(id, true);
        }
        if maximized {
            self.notify_maximized(id, true);
        }
        if minimized {
            self.notify_minimized(id, true);
        }

        // Announce it outside the compositor too, now that it has a title and
        // an app id — before that there is nothing worth listing.
        let handle = self
            .foreign_toplevel_state
            .new_toplevel::<Self>(&title, &app_id);
        if let Some(view) = self.views.get_mut(id) {
            view.foreign = Some(handle);
        }
        // And on the older protocol, which is the one a taskbar can act
        // through. Both describe the same windows: a client that binds one of
        // them must not see a different desktop from a client that binds the
        // other. The outputs it is already on go with it — usually none, at
        // this point, since the shell has not laid it out yet — and
        // `foreign_toplevel::ForeignToplevelState::set_outputs` is what keeps
        // that list true once the shell starts moving it around.
        let outputs = match self.views.get(id) {
            Some(view) => self.space.outputs_for_element(&view.window),
            None => Vec::new(),
        };
        let dh = self.display_handle.clone();
        self.foreign_management_state.add::<Self>(
            &dh,
            id,
            &title,
            &app_id,
            (
                self.focused == id && !minimized,
                maximized,
                minimized,
                fullscreen,
            ),
            outputs,
            parent,
        );

        // Watch for the shell answering. A window that maps and is never given
        // a rectangle is invisible for ever, and a shell that has stopped
        // answering gives no other sign — the session looks like a black
        // screen with a working keyboard. One deadline for the session rather
        // than one added here per window: the last one armed is the one that
        // speaks, so a page that is slow for the tenth window does not get ten
        // verdicts. See `ViewportState::arm_watchdog`.
        self.arm_watchdog();
    }
}

impl BufferHandler for ViewportState {
    /// Remember to drop whatever a renderer made from this buffer.
    ///
    /// The Vulkan renderer holds one image per shm `wl_buffer` it has uploaded
    /// so that a client painting every frame is not reallocated every frame,
    /// and those entries are keyed by an object id that says nothing when the
    /// object dies. Nothing else would ever clear them — see
    /// `ViewportState::dead_buffers` for what that cost while a screen share
    /// was keeping every client painting.
    ///
    /// Queued rather than done here: this arrives on the client's dispatch,
    /// and the renderer to tell can be moved out of the state at that moment.
    fn buffer_destroyed(&mut self, buffer: &wl_buffer::WlBuffer) {
        self.dead_buffers.push(buffer.clone());
    }
}

impl ShmHandler for ViewportState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

/// How many carried acquire points may be remembered at once.
///
/// One per live surface and replaced on that surface's next commit, so a
/// normal desktop holds a handful. The cap is for the client that commits
/// thousands of surfaces, each carrying a fence it never signals: the map is
/// a guard, and an unbounded guard is its own denial of service.
const MAX_CARRIED_ACQUIRE_POINTS: usize = 64;

/// Keep `points` at `limit`, dropping a signalled entry first.
///
/// A signalled point is a dead entry: its fence has fired, so no capture
/// needs to hold back behind it (the capture path drops such entries on
/// sight), and giving its slot up loses nothing. A pending point is the
/// opposite — it is the live hazard the whole carried-points map exists
/// for, the GPU work a capture readback must not queue behind. Dropping
/// pending entries ahead of signalled ones therefore threw away the
/// entries still doing work to keep the ones already done, and let a
/// capture proceed unsynchronised past a fence that was still ahead of
/// it. Only when every entry is pending does the trim give up a live
/// point, which is what keeps a client committing never-signalling
/// fences from pinning the map — and capture — forever; the newest point
/// is inserted after the trim, so it is never that victim. The predicate
/// is passed in so this stays testable without a DRM device.
fn trim_carried_acquire_points<K, V>(
    points: &mut HashMap<K, V>,
    limit: usize,
    is_signalled: impl Fn(&V) -> bool,
) where
    K: Eq + Hash + Clone,
{
    while points.len() > limit {
        let victim = points
            .iter()
            .find(|(_, point)| is_signalled(point))
            .map(|(id, _)| id.clone())
            .or_else(|| points.keys().next().cloned());
        let Some(victim) = victim else {
            break;
        };
        points.remove(&victim);
    }
}

/// Insert `value` under `key`, keeping the map within `limit` entries.
///
/// Room is made only when the key is new: replacing a surface's own point
/// grows nothing, so trimming ahead of it evicted some other surface's
/// entry to make space nobody needed. The trim itself is
/// `trim_carried_acquire_points` to `limit - 1`, so the map holds at most
/// `limit` once the new entry is in — and the entry just inserted, the
/// one describing the work just queued, is never the victim.
fn insert_carried_acquire_point<K, V>(
    points: &mut HashMap<K, V>,
    limit: usize,
    key: K,
    value: V,
    is_signalled: impl Fn(&V) -> bool,
) where
    K: Eq + Hash + Clone,
{
    if !points.contains_key(&key) && points.len() >= limit {
        trim_carried_acquire_points(points, limit.saturating_sub(1), is_signalled);
    }
    points.insert(key, value);
}

#[cfg(test)]
mod carried_acquire_tests {
    use super::{insert_carried_acquire_point, trim_carried_acquire_points};
    use std::collections::HashMap;

    /// `true` once the fence has signalled: the entry is dead weight.
    fn signalled(point: &bool) -> bool {
        *point
    }

    #[test]
    fn the_cap_drops_a_signalled_point_before_a_pending_one() {
        let mut points = HashMap::new();
        points.insert(1u32, true); // signalled: no capture waits behind it
        points.insert(2u32, false); // pending: the live hazard

        // Make room the way the commit path does, before inserting the newest
        // point, so the point just committed is never the one dropped.
        trim_carried_acquire_points(&mut points, 1, signalled);
        points.insert(3u32, false);

        assert_eq!(points.len(), 2);
        assert!(
            !points.contains_key(&1),
            "the signalled entry goes first: it describes no work ahead"
        );
        assert!(points.contains_key(&2), "the pending entry survives");
        assert!(points.contains_key(&3));
    }

    #[test]
    fn the_cap_still_fits_the_newest_point_when_everything_is_pending() {
        let mut points = HashMap::new();
        for id in 1..=3u32 {
            points.insert(id, false);
        }
        trim_carried_acquire_points(&mut points, 2, signalled);
        assert_eq!(points.len(), 2);
    }

    #[test]
    fn replacing_a_surfaces_point_at_the_cap_evicts_nobody() {
        let mut points = HashMap::new();
        points.insert(1u32, true);
        points.insert(2u32, false);

        // The map is at its cap of 2 and this insert only replaces key 2:
        // nothing grows, so no other surface loses its point to make room.
        insert_carried_acquire_point(&mut points, 2, 2u32, false, signalled);

        assert_eq!(points.len(), 2);
        assert!(points.contains_key(&1));
        assert!(points.contains_key(&2));
    }

    #[test]
    fn a_new_key_at_the_cap_makes_room_by_dropping_the_signalled_point() {
        let mut points = HashMap::new();
        points.insert(1u32, true);
        points.insert(2u32, false);

        insert_carried_acquire_point(&mut points, 2, 3u32, false, signalled);

        assert_eq!(points.len(), 2);
        assert!(!points.contains_key(&1), "the signalled entry goes first");
        assert!(points.contains_key(&2), "the pending entry survives");
        assert!(points.contains_key(&3), "and the newest point is in");
    }

    #[test]
    fn shm_null_and_implicit_commits_drop_the_carried_point() {
        // The pre-commit hook is the only place this can be observed without
        // a DRM device to mint a real `DrmSyncPoint` with (the harness is
        // SHM-only), so pin the three removals in the hook's source: the
        // SHM/null replacement branch, and the implicit-fence fall-through.
        let source = include_str!("compositor.rs");
        let start = source
            .find("add_pre_commit_hook::<Self, _>")
            .expect("the pre-commit hook registration");
        let hook = source[start..]
            .split("fn commit(")
            .next()
            .expect("the pre-commit hook");
        assert!(
            hook.contains("replaced_without_dmabuf"),
            "the hook distinguishes a buffer replacement from a bufferless commit"
        );
        assert_eq!(
            hook.matches("state.carried_acquire_points.remove(&surface.id());")
                .count(),
            2,
            "one removal for SHM/null replacements, one for the implicit fence"
        );
    }
}
