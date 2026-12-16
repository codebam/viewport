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

/// The same bound for `ext-image-copy-capture` frames, and one client's share
/// of it.
///
/// The door is different and the cost is the same: each frame composites and
/// reads back on the frame pass. A client holds one outstanding frame per
/// session — Smithay refuses a second `create_frame` before the last frame is
/// destroyed — but nothing bounds how many sessions it makes, so counting
/// every client's frames against one number let a single client take the whole
/// budget and leave the recorder behind it refused. The share is what a client
/// may hold on its own; the total is what one pass may be made to composite
/// however many clients are asking.
///
/// The share is generous on purpose: a session per monitor plus one per window
/// is what a recorder of a whole desk looks like, and being refused a frame is
/// a dropped frame in the recording.
const MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT: usize = 8;

/// Every client's frames together, counted against
/// [`MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT`] per client. Four clients' worth:
/// far more than a desk serves at once, and still a bound on the readbacks one
/// pass can be made to do.
const MAX_PENDING_CAPTURE_FRAMES: usize = MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT * 4;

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
            queued_at: std::time::Instant::now(),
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
                let geometry = self.window_capture_geometry(id)?;
                (
                    format!("view {id}"),
                    (geometry.size.w, geometry.size.h).into(),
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
            .retain(|pending| pending.frame != frame);
    }

    fn frame(
        &mut self,
        session: &smithay::wayland::image_copy_capture::SessionRef,
        frame: smithay::wayland::image_copy_capture::Frame,
    ) {
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;

        tracing::debug!("a capture frame was asked for");
        // Stopped, not Unknown: the source named a screen that was unplugged
        // or a window that closed, and neither is coming back.
        let Some(target) = target_of(self, &session.source()) else {
            frame.fail(FailureReason::Stopped);
            return;
        };
        // The source still resolves, but may be nothing a render pass can
        // draw: an output taken out of the desktop, or a window that has been
        // unmapped or minimized since its session was made. Queueing for one
        // held the client's `wl_buffer` (and, with it, the capture pool) until
        // the housekeeping tick noticed a second later and answered `Stopped`;
        // the same answer is owed now, and no queue entry is made at all.
        // `Stopped` rather than `Unknown` for the tick's own reason: the
        // source is not capturable now, and retrying will not make it so.
        if !self.capture_target_servable(&target) {
            tracing::debug!(
                "image capture: refusing a frame whose source is no longer drawn by any output"
            );
            frame.fail(FailureReason::Stopped);
            return;
        }
        // What the copy will be composited at, which is the size the client's
        // buffer was negotiated for. `None` here is a source with no size to
        // give — an output that is in the desktop but has no mode — and there
        // is no picture to copy for it.
        let Some(expected_size) = crate::state::capture_expected_size(self, &target) else {
            tracing::debug!("image capture: refusing a frame of a source with no size");
            frame.fail(FailureReason::Stopped);
            return;
        };
        // Held frames are offscreen composites and readbacks in the frame
        // pass, bounded per client and in total: one client's share is not the
        // whole queue, and no number of clients can make one pass compose
        // without end. `Unknown` is the protocol's general failure; a frame
        // refused for backlog was not served and cannot claim `Stopped`, which
        // says the source went away. A frame whose client has disconnected
        // carries no id and is counted against the total only — the tick reaps
        // it rather than the queue reserving a share for a client that is gone.
        let client = session.client().map(|client| client.id());
        let by_client = client.as_ref().map_or(0, |client| {
            self.pending_capture_frames
                .iter()
                .filter(|pending| pending.client.as_ref() == Some(client))
                .count()
        });
        if by_client >= MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT
            || self.pending_capture_frames.len() >= MAX_PENDING_CAPTURE_FRAMES
        {
            tracing::debug!(
                "image capture: {by_client} frame(s) already queued for this client, {} overall; \
                 refusing another",
                self.pending_capture_frames.len()
            );
            frame.fail(FailureReason::Unknown);
            return;
        }
        // The buffer's whole geometry, checked now rather than after a full
        // composite: Smithay has already validated the buffer against the
        // constraints the session was given at `capture` time, but those
        // constraints are a snapshot — a modeset, a rotation or a window
        // resize since leaves a buffer that was the right size for a picture
        // this compositor will no longer compose. Serving it would copy a
        // wrong-sized sub-rectangle, or draw into the top-left of a buffer the
        // client reads out whole, so it fails `BufferConstraints` before any
        // compositing — the reason that tells a client to reallocate and
        // retry. Exact size, not "at least": the protocol's `buffer_size` says
        // the client must attach buffers that match it, and a larger one is a
        // picture that fills only part of what the client then reads.
        let buffer = frame.buffer();
        let fits = match smithay::backend::renderer::buffer_type(&buffer) {
            // Shared memory: its declared width and height, plus offset,
            // stride and the far edge of the mapping.
            Some(smithay::backend::renderer::BufferType::Shm) => {
                shm_buffer_fits(&buffer, expected_size)
            }
            // A DMA-BUF is bound and drawn into directly, so there is no
            // geometry of its own to check beyond its size.
            Some(smithay::backend::renderer::BufferType::Dma) => {
                dmabuf_fits(&buffer, expected_size)
            }
            // Neither, or a buffer nobody manages any more: not a shape this
            // protocol can serve. `BufferConstraints` is what Smithay's own
            // `capture`-time validation answers for these, so it is the answer
            // a client already knows here.
            _ => false,
        };
        if !fits {
            tracing::warn!(
                "image capture: refusing a frame whose buffer does not match the {}x{} being captured",
                expected_size.w,
                expected_size.h
            );
            frame.fail(FailureReason::BufferConstraints);
            return;
        }
        self.pending_capture_frames
            .push(crate::state::PendingCaptureFrame {
                target,
                frame,
                queued_at: std::time::Instant::now(),
                expected_size: Some(expected_size),
                client,
            });
        // An idle desktop draws nothing, and a screenshot of an idle desktop
        // is the ordinary case.
        self.needs_render = true;
    }
}

/// Whether the shared-memory `buffer` is exactly the `size` being captured:
/// the same whole-geometry check the screencopy queue makes
/// (`buffer_fits_region` in `screencopy.rs`, sharing `shm_buffer_geometry` in
/// `state.rs`) — declared width/height, plus offset, stride and the far edge
/// of the mapping.
///
/// The size is an equality, not a lower bound. The protocol's `buffer_size`
/// says the client must attach buffers that match the size the session
/// advertised, and a larger one is not merely untidy: the copy fills the
/// top-left of it and the client reads its own buffer out whole, so what it
/// gets is a picture with a border of whatever the buffer held before. A
/// buffer that is not shared memory cannot hold one either.
fn shm_buffer_fits(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
) -> bool {
    smithay::wayland::shm::with_buffer_contents(buffer, |_ptr, len, data| {
        data.width == size.w
            && data.height == size.h
            && crate::state::shm_buffer_geometry(
                data.offset,
                data.stride,
                len,
                size.w.max(0) as usize * 4,
                size.h.max(0) as usize,
            )
            .is_ok()
    })
    .unwrap_or(false)
}

/// Whether the DMA-BUF `buffer` is exactly the `size` being captured.
///
/// A DMA-BUF is bound and composited into directly, so there is no offset or
/// stride of its own to check: the renderer draws the whole picture this
/// capture composed at, into the whole buffer. What it must therefore be is
/// the right size. Smithay's `capture`-time validation only knows the
/// constraints the session was given, which go stale — an output whose mode
/// grew, or a window that was resized, leaves a buffer that is no longer the
/// size of the picture. Composited into anyway, the picture fills the top-left
/// of it and the client reads the rest out as part of the same frame, which is
/// the same wrong-sized copy the shared-memory half refuses.
fn dmabuf_fits(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
) -> bool {
    use smithay::backend::allocator::Buffer as _;

    smithay::wayland::dmabuf::get_dmabuf(buffer)
        .map(|dmabuf| {
            let buffer_size = dmabuf.size();
            buffer_size.w == size.w && buffer_size.h == size.h
        })
        .unwrap_or(false)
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

/// Wire tests for the image-copy queue, driven over a socketpair against
/// a real `ViewportState` through the shared test client: a frame whose
/// buffer was sized to stale session constraints is refused at queue
/// time, and a queued frame expires on the housekeeping deadline.
#[cfg(test)]
mod image_copy_wire_tests {
    use smithay::output::Mode;
    use smithay::utils::Transform;
    use wayland_client::protocol::wl_shm as shm_c;
    use wayland_protocols::ext::image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1 as frame_c, ext_image_copy_capture_session_v1 as session_c,
    };

    use super::super::test_client::{make_shm_buffer_format, Harness};
    use super::{MAX_PENDING_CAPTURE_FRAMES, MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT};

    /// A session over the harness output, with its source kept alive by
    /// the compositor. Returns the session proxy.
    fn output_session(h: &mut Harness) -> session_c::ExtImageCopyCaptureSessionV1 {
        // The harness maps its output but never advertises it: creating a
        // `wl_output` global is a backend's job (`udev`/`headless` do it),
        // so do it here and pump once for the client to bind it.
        if h.client.output.is_none() {
            let _global = h
                ._output
                .create_global::<crate::state::ViewportState>(&h.state.display_handle);
            h.pump();
        }
        let qh = h.queue.handle();
        let output = h.client.output.clone().expect("the harness output global");
        let source_manager = h
            .client
            .capture_source_manager
            .clone()
            .expect("the output capture source manager");
        let source = source_manager.create_source(&output, &qh, ());
        let manager = h
            .client
            .copy_capture_manager
            .clone()
            .expect("the image copy capture manager");
        let session = manager.create_session(
            &source,
            wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::Options::empty(),
            &qh,
            (),
        );
        h.pump();
        session
    }

    /// Set the harness output's mode: what `capture_constraints` reads
    /// when a session is created, and what the serve path revalidates
    /// against when a frame is served.
    fn set_output_mode(h: &mut Harness, width: i32, height: i32) {
        let mode = Mode {
            size: (width, height).into(),
            refresh: 60_000,
        };
        h._output
            .change_current_state(Some(mode), Some(Transform::Normal), None, None);
    }

    /// Create a frame on `session`, attach `width`x`height`, capture it,
    /// and wait for the wire answer (`failed` or `ready`).
    fn capture_with(
        h: &mut Harness,
        session: &session_c::ExtImageCopyCaptureSessionV1,
        width: i32,
        height: i32,
    ) {
        let qh = h.queue.handle();
        let frame: frame_c::ExtImageCopyCaptureFrameV1 = session.create_frame(&qh, ());
        let shm = h.client.shm.clone().expect("wl_shm");
        let buffer =
            make_shm_buffer_format(&shm, &qh, width, height, "imgcap", shm_c::Format::Xrgb8888);
        frame.attach_buffer(&buffer);
        frame.capture();
        h.pump();
    }

    /// The mode grows between `create_session` and `capture`: the buffer
    /// sized to the session's (now stale) constraints passes Smithay's
    /// capture-time validation, but cannot hold the copy at the current
    /// mode — so it is refused with `buffer_constraints` at queue time,
    /// before any compositing, and never joins the pending queue.
    #[test]
    fn a_buffer_sized_to_stale_constraints_is_refused_at_queue_time() {
        let mut h = Harness::new("ics");
        set_output_mode(&mut h, 320, 200);
        let session = output_session(&mut h);
        assert!(
            h.client.capture_buffer_sizes.contains(&(320, 200)),
            "the session negotiated the small mode: {:?}",
            h.client.capture_buffer_sizes
        );

        // The output modesets larger; the session's constraints are now
        // stale (nothing re-negotiates them), and a buffer sized to them
        // passes Smithay's validate but not this queue's geometry check.
        set_output_mode(&mut h, 640, 400);
        capture_with(&mut h, &session, 320, 200);

        assert_eq!(
            h.client.capture_frame_failures,
            vec![1],
            "buffer_constraints (1), refused at queue time"
        );
        assert!(
            !h.client.capture_frame_ready,
            "a refused frame must never claim ready"
        );
        assert!(
            h.state.pending_capture_frames.is_empty(),
            "a refused frame is never queued"
        );
    }

    /// A buffer sized to the current mode queues normally: the frame
    /// joins the pending queue (it is served by a render pass, which
    /// these tests do not run), not refused.
    #[test]
    fn a_buffer_sized_to_the_current_mode_is_queued() {
        let mut h = Harness::new("ico");
        set_output_mode(&mut h, 320, 200);
        let session = output_session(&mut h);
        capture_with(&mut h, &session, 320, 200);

        assert!(
            h.client.capture_frame_failures.is_empty(),
            "a well-sized buffer is not refused: {:?}",
            h.client.capture_frame_failures
        );
        assert_eq!(
            h.state.pending_capture_frames.len(),
            1,
            "the frame waits for its render pass"
        );
        assert_eq!(
            h.state.pending_capture_frames[0].expected_size,
            Some((320, 200).into()),
            "the size it negotiated is recorded for the serve-time check"
        );
    }

    /// A queued frame that outwaits the deadline — behind a fence that
    /// never signals, or an output that is never drawn — is expired by
    /// the housekeeping reap with the retryable `Unknown` reason, and
    /// leaves the queue (and with it the capture pool unpinned).
    #[test]
    fn a_queued_frame_expires_after_the_queue_deadline() {
        let mut h = Harness::new("ice");
        set_output_mode(&mut h, 320, 200);
        let session = output_session(&mut h);
        capture_with(&mut h, &session, 320, 200);
        assert_eq!(h.state.pending_capture_frames.len(), 1);

        // Backdate the queue entry past the deadline, then run the reap
        // the housekeeping tick runs.
        h.state.pending_capture_frames[0].queued_at =
            std::time::Instant::now() - crate::screenshot::SCREENSHOT_TIMEOUT;
        h.state.reap_pending_capture_frames();
        h.pump();

        assert!(
            h.state.pending_capture_frames.is_empty(),
            "the expired frame leaves the queue"
        );
        assert_eq!(
            h.client.capture_frame_failures,
            vec![0],
            "unknown (0): the wait ran out, the source is still there"
        );
        assert!(
            !h.client.capture_frame_ready,
            "an expired frame must never claim ready"
        );
    }

    /// A buffer *larger* than the mode is refused at queue time too.
    /// Smithay's capture-time validation refuses only one that is too small,
    /// and the copy would fill the top-left of a larger buffer while the client
    /// reads the whole of it out as one frame — a picture with a border of
    /// whatever the buffer held before. `buffer_constraints` is the answer, and
    /// nothing joins the queue.
    #[test]
    fn a_buffer_larger_than_the_mode_is_refused_at_queue_time() {
        let mut h = Harness::new("icb");
        set_output_mode(&mut h, 320, 200);
        let session = output_session(&mut h);
        capture_with(&mut h, &session, 480, 300);

        assert_eq!(
            h.client.capture_frame_failures,
            vec![1],
            "buffer_constraints (1), refused at queue time"
        );
        assert!(
            h.state.pending_capture_frames.is_empty(),
            "a refused frame is never queued"
        );
    }

    /// The source has left the desktop since the session was made: the frame is
    /// answered `stopped` now rather than queued to wait for a render pass that
    /// will never come — the same answer the housekeeping tick gives it a
    /// second later, without the client's buffer being pinned until then.
    #[test]
    fn a_frame_for_a_source_that_left_the_desktop_is_refused_at_queue_time() {
        let mut h = Harness::new("icg");
        set_output_mode(&mut h, 320, 200);
        let session = output_session(&mut h);

        // What unplugging a head does with its space entry.
        h.state.space.unmap_output(&h._output);
        capture_with(&mut h, &session, 320, 200);

        assert_eq!(
            h.client.capture_frame_failures,
            vec![2],
            "stopped (2): the source is not capturable, and retrying will not make it so"
        );
        assert!(
            h.state.pending_capture_frames.is_empty(),
            "a refused frame is never queued"
        );
    }

    /// One client's frames are bounded by its own share of the queue, not by
    /// the whole of it, so a client that opens a session per request fills its
    /// share and is then refused instead of taking every slot and leaving the
    /// next client's recorder refused. Two clients cannot be driven from one
    /// test client, so this pins the share itself and the fact that the total
    /// is larger than a share — which is the room the other client has.
    #[test]
    fn one_client_cannot_fill_the_whole_capture_queue() {
        const _: () = assert!(
            MAX_PENDING_CAPTURE_FRAMES > MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT,
            "a share smaller than the total is what leaves room for another client"
        );
        let mut h = Harness::new("icl");
        set_output_mode(&mut h, 320, 200);
        // One session per frame, because a session holds one outstanding frame
        // at a time: sessions are the thing a client inflates to fill a queue.
        let sessions: Vec<_> = (0..=MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT)
            .map(|_| output_session(&mut h))
            .collect();
        for session in &sessions {
            capture_with(&mut h, session, 320, 200);
        }

        assert_eq!(
            h.state.pending_capture_frames.len(),
            MAX_PENDING_CAPTURE_FRAMES_PER_CLIENT,
            "the client holds its own share, and no more than it"
        );
        assert_eq!(
            h.client.capture_frame_failures,
            vec![0],
            "unknown (0): refused for backlog, not for a source that is gone"
        );
    }
}
