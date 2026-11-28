// SPDX-License-Identifier: GPL-3.0-or-later
//
// Screen and window capture protocol handlers: wlr-screencopy,
// ext-image-capture-source, and ext-image-copy-capture.

use crate::state::ViewportState;

/// How many screencopy requests one output will hold before refusing more.
///
/// A queued copy is not a packet: it is served by compositing the output
/// offscreen and reading the pixels back, once per entry, in the frame pass.
/// The protocol has no flow control, so one client can ask for thousands in a
/// single flush — a screenshot program, or a client that is merely broken —
/// and the main loop then spends the next minutes of readbacks servicing a
/// backlog nobody will look at, with input and every other client waiting.
/// This is the same bound the tree already puts on clipboard readers and
/// screenshot encoders; a copy past it is told `failed` at once, which is the
/// protocol's own answer for a copy that will not be served.
const MAX_PENDING_COPIES_PER_OUTPUT: usize = 8;

/// The same bound for `ext-image-copy-capture` frames, across every session.
///
/// The door is different and the cost is the same: each frame composites and
/// reads back on the frame pass. Sessions are already capped by their own
/// protocol object count; a backlog is not.
const MAX_PENDING_CAPTURE_FRAMES: usize = 8;

impl crate::screencopy::ScreencopyHandler for ViewportState {
    fn queue_copy(
        &mut self,
        frame: &smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        state: &crate::screencopy::FrameState,
        buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
        with_damage: bool,
    ) -> Result<(), String> {
        // Bounded before queued, not after: the bound is about how much work
        // one output's next frame may be made to do. A copy past it is
        // answered now — `failed`, the protocol's word for a copy that will
        // not be served — rather than held until a frame nobody asked for.
        let queued = self
            .pending_copies
            .iter()
            .filter(|copy| copy.output == state.output)
            .count();
        if queued >= MAX_PENDING_COPIES_PER_OUTPUT {
            tracing::debug!(
                "screencopy: {queued} copies already queued for this output; refusing another"
            );
            frame.failed();
            return Ok(());
        }
        self.pending_copies.push(crate::state::PendingCopy {
            frame: frame.clone(),
            buffer: buffer.clone(),
            output: state.output.clone(),
            region: state.region,
            overlay_cursor: state.overlay_cursor,
            with_damage,
        });
        // The copy happens when the output is next drawn, so something has to
        // ask for a draw. An idle desktop draws nothing, and a screenshot of
        // an idle desktop is the ordinary case.
        self.needs_render = true;
        Ok(())
    }
}

/// The standardised capture protocols, which is what a current
/// xdg-desktop-portal reaches for before wlr-screencopy.
///
/// A source is a thing that can be captured: a screen, or one window.
///
/// Windows were declined here for a while, on the grounds that a window
/// captured apart from the desktop loses the frame the shell drew around it
/// and so is not what the picker showed. The screencast portal then had to
/// offer windows anyway — offering them is the whole reason to own that
/// interface — and `read_window_pixels` composites a window's own surface tree
/// for it. So the capability exists and is already shipped; declining it only
/// here left a client that speaks the standard protocol worse off than one
/// going through the portal, for no difference in the picture either gets.
impl smithay::wayland::image_capture_source::ImageCaptureSourceHandler for ViewportState {
    fn source_destroyed(
        &mut self,
        source: smithay::wayland::image_capture_source::ImageCaptureSource,
    ) {
        self.capture_sources.retain(|held| held != &source);
    }
}

impl smithay::wayland::image_capture_source::OutputCaptureSourceHandler for ViewportState {
    fn output_capture_source_state(
        &mut self,
    ) -> &mut smithay::wayland::image_capture_source::OutputCaptureSourceState {
        &mut self.output_capture_source_state
    }

    fn output_source_created(
        &mut self,
        source: smithay::wayland::image_capture_source::ImageCaptureSource,
        output: &smithay::output::Output,
    ) {
        // Weakly: a source outliving its monitor must not keep the output
        // alive, and a capture of a monitor that has been unplugged has
        // nothing to copy.
        source.user_data().insert_if_missing(|| output.downgrade());
        // Held, because the client destroys its own object as soon as it has
        // a session and the source is reference counted: letting it go here
        // stops the session out from under a capture that is already running.
        self.capture_sources.push(source);
    }
}

impl smithay::wayland::image_capture_source::ToplevelCaptureSourceHandler for ViewportState {
    fn toplevel_capture_source_state(
        &mut self,
    ) -> &mut smithay::wayland::image_capture_source::ToplevelCaptureSourceState {
        &mut self.toplevel_capture_source_state
    }

    fn toplevel_source_created(
        &mut self,
        source: smithay::wayland::image_capture_source::ImageCaptureSource,
        toplevel: smithay::wayland::foreign_toplevel_list::ForeignToplevelHandle,
    ) {
        // The view id, not the handle and not the window. A `Window` is a
        // handle into the `Space` that a remap invalidates; the id is what the
        // shell, the portal and the IPC all name this window by, and resolving
        // it at capture time is what makes a closed window fail rather than
        // draw whatever took its place.
        // By identifier: `ForeignToplevelHandle` is not `PartialEq` and its
        // `Arc` is private, but the identifier is the 32 random characters the
        // protocol itself uses to tell two toplevels apart.
        let wanted = toplevel.identifier();
        let Some(id) = self
            .views
            .iter()
            .find(|view| {
                view.foreign
                    .as_ref()
                    .is_some_and(|handle| handle.identifier() == wanted)
            })
            .map(|view| view.id)
        else {
            // A handle for a window that has already gone. The source stays
            // valid — the protocol has no way to refuse one — and every frame
            // asked of it fails, which is what a client that raced a close
            // has to handle anyway.
            tracing::debug!("a capture source was made from a toplevel that no longer exists");
            return;
        };
        source.user_data().insert_if_missing(|| ViewCapture(id));
        // Held for the same reason an output source is: the client destroys
        // its own object as soon as it has a session.
        self.capture_sources.push(source);
    }
}

/// The view a toplevel capture source names, in its user data.
///
/// A newtype rather than a bare `u32` so it cannot collide with anything else
/// stored there — `UserDataMap` is keyed by type.
struct ViewCapture(u32);

impl smithay::wayland::image_copy_capture::ImageCopyCaptureHandler for ViewportState {
    fn image_copy_capture_state(
        &mut self,
    ) -> &mut smithay::wayland::image_copy_capture::ImageCopyCaptureState {
        &mut self.image_copy_capture_state
    }

    fn capture_constraints(
        &mut self,
        source: &smithay::wayland::image_capture_source::ImageCaptureSource,
    ) -> Option<smithay::wayland::image_copy_capture::BufferConstraints> {
        let (what, size) = match target_of(self, source)? {
            crate::state::CaptureTarget::Output(output) => {
                let size = output
                    .current_mode()
                    .map(|mode| output.current_transform().transform_size(mode.size))?;
                (output.name(), size)
            }
            // The window's own size, upright, because that is what it is
            // composited at. Not the screen's, and not turned by the screen's
            // transform: a window is not rotated by the monitor it is on.
            crate::state::CaptureTarget::Window(id) => {
                let view = self.views.get(id)?;
                let geometry = self.space.element_geometry(&view.window)?;
                (
                    format!("view {id}"),
                    (geometry.size.w.max(1), geometry.size.h.max(1)).into(),
                )
            }
        };
        tracing::debug!(
            "capture constraints for {}: {}x{}, dmabuf {}",
            what,
            size.w,
            size.h,
            if self.capture_dmabuf_constraints().is_some() {
                "yes"
            } else {
                "no"
            }
        );
        Some(smithay::wayland::image_copy_capture::BufferConstraints {
            size: (size.w, size.h).into(),
            // Shared memory only, as with screencopy: a client asking for a
            // picture has to be able to read the pixels, and XRGB rather than
            // ARGB because a screenshot has no transparency to carry.
            shm: vec![smithay::reexports::wayland_server::protocol::wl_shm::Format::Xrgb8888],
            // And a dmabuf where there is a GPU to allocate on. A recorder
            // needs this one: shared memory means reading every pixel back
            // across the bus per frame, which is affordable for a screenshot
            // and not for a video.
            dma: self.capture_dmabuf_constraints(),
        })
    }

    fn new_session(&mut self, session: smithay::wayland::image_copy_capture::Session) {
        tracing::debug!("a capture session was created");
        // Held. Dropping a session sends `stopped` to the client, so letting
        // this one go is telling a recorder the compositor has stopped
        // capturing before it has begun — which it did, and the client's own
        // first `capture` came back failed.
        self.capture_sessions.push(session);
    }

    fn session_destroyed(&mut self, session: smithay::wayland::image_copy_capture::SessionRef) {
        self.capture_sessions.retain(|held| **held != session);
    }

    /// The frame object went away before the copy was served.
    ///
    /// The client is gone, or it destroyed a frame it is no longer waiting
    /// on. Its `Frame` would otherwise stay in `pending_capture_frames`,
    /// pinning the client's `wl_buffer` and keeping the capture pool from
    /// being released. The reference names the same protocol object, which
    /// is what `Frame`'s equality with `FrameRef` compares.
    fn frame_aborted(&mut self, frame: smithay::wayland::image_copy_capture::FrameRef) {
        self.pending_capture_frames
            .retain(|(_, pending)| pending != &frame);
    }

    fn frame(
        &mut self,
        session: &smithay::wayland::image_copy_capture::SessionRef,
        frame: smithay::wayland::image_copy_capture::Frame,
    ) {
        tracing::debug!("a capture frame was asked for");
        // Stopped, not Unknown: the source named a screen that was unplugged
        // or a window that closed, and neither is coming back.
        let Some(target) = target_of(self, &session.source()) else {
            frame.fail(
                smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::Stopped,
            );
            return;
        };
        // The same bound as `queue_copy`'s, for the same reason: every held
        // frame is an offscreen composite and a readback in the frame pass.
        // `Unknown` is the protocol's general failure; a frame refused for
        // backlog was not served and cannot claim `Stopped`, which says the
        // source went away.
        if self.pending_capture_frames.len() >= MAX_PENDING_CAPTURE_FRAMES {
            tracing::debug!(
                "image capture: {} frames already queued; refusing another",
                self.pending_capture_frames.len()
            );
            frame.fail(
                smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::Unknown,
            );
            return;
        }
        self.pending_capture_frames.push((target, frame));
        // An idle desktop draws nothing, and a screenshot of an idle desktop
        // is the ordinary case.
        self.needs_render = true;
    }
}

/// What a capture source names, if it still exists.
///
/// Both arms can come back `None`, and for the same reason: a source outlives
/// what it points at. An unplugged monitor's `WeakOutput` stops upgrading and
/// a closed window's id stops resolving, which is how a session over either
/// one starts failing its frames instead of drawing something else.
fn target_of(
    state: &ViewportState,
    source: &smithay::wayland::image_capture_source::ImageCaptureSource,
) -> Option<crate::state::CaptureTarget> {
    if let Some(output) = source
        .user_data()
        .get::<smithay::output::WeakOutput>()
        .and_then(|weak| weak.upgrade())
    {
        return Some(crate::state::CaptureTarget::Output(output));
    }
    let id = source.user_data().get::<ViewCapture>()?.0;
    state
        .views
        .get(id)
        .map(|_| crate::state::CaptureTarget::Window(id))
}
