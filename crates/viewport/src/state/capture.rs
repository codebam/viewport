// SPDX-License-Identifier: GPL-3.0-or-later
//
// Hit testing and the output/window image capture paths.

use super::*;

/// Offscreen compositing + pixel readback specification shared across desk,
/// output, and window readback paths.
struct ReadSpec {
    render_size: smithay::utils::Size<i32, smithay::utils::Physical>,
    read_rect: smithay::utils::Rectangle<i32, smithay::utils::Buffer>,
    scale: f64,
    what: &'static str,
}

/// Failure modes for compositor capture and readback paths, mapped directly to
/// `ext-image-copy-capture` failure reasons.
#[derive(Debug)]
pub enum CaptureError {
    /// Client shared-memory buffer dimensions, stride, or mapping mismatch.
    BufferConstraints(String),
    /// Capture source (window, output, or monitor layout) is no longer present.
    Stopped(&'static str),
    /// Renderer, DMA-BUF bind, sync wait, or readback failure.
    Backend(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BufferConstraints(msg) | Self::Backend(msg) => f.write_str(msg),
            Self::Stopped(msg) => f.write_str(msg),
        }
    }
}

impl CaptureError {
    /// Protocol failure reason corresponding to this capture error.
    pub fn failure_reason(
        &self,
    ) -> smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason{
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;
        match self {
            Self::BufferConstraints(_) => FailureReason::BufferConstraints,
            Self::Stopped(_) => FailureReason::Stopped,
            Self::Backend(_) => FailureReason::Unknown,
        }
    }
}

/// How long a queued screencopy or image-capture frame may wait for a render
/// pass before the housekeeping tick (and the capture gate, which runs on the
/// render path) gives up on it.
///
/// The same ten seconds a portal screenshot waits (`SCREENSHOT_TIMEOUT` in
/// `screenshot.rs`), for the same reason: a pass stalled behind a fence that
/// never signals, or an output that is never drawn, must not hold the client
/// waiting — or pin its buffer, and with screencopy the capture pool — for
/// the rest of the session. Expiry answers `failed` (screencopy) /
/// `Unknown` (image-copy, a retryable runtime error rather than a source
/// that went away) instead of silence.
pub(super) const CAPTURE_QUEUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether `region` still lies wholly on an output of `mode_size`.
///
/// A screencopy region is frozen when the client asks, against the mode the
/// output then had; a modeset or rotation between queueing and serving can
/// leave it describing pixels that are no longer there. Serving it anyway
/// copies a wrong sub-rectangle (or fails only after a full composite), so
/// the serve paths revalidate against the current mode first and fail the
/// frame from the stale rect rather than reading it. The additions are in
/// `i64`: `loc + size` can overflow `i32` on exactly the extremes a client
/// is free to send.
fn capture_region_servable(
    region: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
    mode_size: smithay::utils::Size<i32, smithay::utils::Physical>,
) -> bool {
    region.size.w > 0
        && region.size.h > 0
        && region.loc.x >= 0
        && region.loc.y >= 0
        && region.loc.x as i64 + region.size.w as i64 <= mode_size.w as i64
        && region.loc.y as i64 + region.size.h as i64 <= mode_size.h as i64
}

/// Whether a capture negotiated at `expected` size can still be served at
/// `current`.
///
/// `expected` is the source size recorded when the frame was queued; a
/// modeset, rotation or window resize since then means the client's buffer
/// was sized for a picture this compositor will no longer compose, so the
/// frame fails `BufferConstraints` rather than copying a wrong-sized
/// sub-rectangle. `None` on either side: an unknown expectation (nothing was
/// recorded) imposes nothing, but a known expectation against a source with
/// no current size has nothing to serve.
fn capture_expected_size_matches(
    expected: Option<smithay::utils::Size<i32, smithay::utils::Physical>>,
    current: Option<smithay::utils::Size<i32, smithay::utils::Physical>>,
) -> bool {
    match (expected, current) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(expected), Some(current)) => expected.w == current.w && expected.h == current.h,
    }
}

/// Shared renderer capabilities needed to build capture element trees.
pub trait CaptureRenderer:
    Renderer
    + smithay::backend::renderer::ImportAll
    + smithay::backend::renderer::ImportMem
    + smithay::backend::renderer::ImportDma
    + crate::background_effect::BackgroundEffectRenderer
where
    <Self as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
    <Self as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
{
}

impl<R> CaptureRenderer for R
where
    R: Renderer
        + smithay::backend::renderer::ImportAll
        + smithay::backend::renderer::ImportMem
        + smithay::backend::renderer::ImportDma
        + crate::background_effect::BackgroundEffectRenderer,
    <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
    <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
{
}

/// Renderer capabilities for compositing directly into a client DMA-BUF.
pub trait DmabufCaptureRenderer:
    CaptureRenderer + Bind<smithay::backend::allocator::dmabuf::Dmabuf>
where
    <Self as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
    <Self as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
{
}

impl<R> DmabufCaptureRenderer for R
where
    R: CaptureRenderer + Bind<smithay::backend::allocator::dmabuf::Dmabuf>,
    <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
    <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
{
}

/// Renderer capabilities for offscreen compositing and pixel readback into `B`.
pub trait OffscreenCaptureRenderer<B>:
    CaptureRenderer + Bind<B> + Offscreen<B> + ExportMem
where
    <Self as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
    <Self as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
{
}

impl<R, B> OffscreenCaptureRenderer<B> for R
where
    R: CaptureRenderer + Bind<B> + Offscreen<B> + ExportMem,
    <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
    <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
{
}

/// The system monotonic clock, which is what a capture's `presentation_time`
/// is in.
///
/// `start_time.elapsed()` is time since this compositor started, which is hours
/// behind the clock a recorder compares against `wl_presentation` and vblank.
fn monotonic_now() -> std::time::Duration {
    let now = smithay::reexports::rustix::time::clock_gettime(
        smithay::reexports::rustix::time::ClockId::Monotonic,
    );
    std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// How many screenshot encoders may be live at once.
///
/// Each one holds a full screen of pixels and PNG-encodes it — tens of
/// megabytes and tens of milliseconds apiece — and they are started from a
/// client's request with nothing else to slow one down: an application
/// driving the Screenshot portal in a loop would otherwise leave one thread
/// and one whole frame per call on the heap, and the portal's promises never
/// expire. Four is far more than a desktop serves at once, and a request
/// past the budget waits for a later pass rather than being refused: the
/// queue it waits in is already bounded by `MAX_PENDING_SCREENSHOTS` and
/// every entry in it expires at `SCREENSHOT_TIMEOUT`, so a burst the queue
/// admitted is served a few slots at a time instead of the overflow being
/// failed by the first pass that drains the queue.
const MAX_SCREENSHOT_ENCODERS: usize = 4;

/// The live screenshot encoders, counted against [`MAX_SCREENSHOT_ENCODERS`].
static LIVE_ENCODERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A slot in the [`LIVE_ENCODERS`] budget, released when the encoder thread
/// that holds it ends.
///
/// Held by the thread rather than by the request, as the clipboard's readers
/// and writers hold theirs: a slow encoder then refuses its successors
/// instead of queueing work behind a thread nobody is waiting on.
struct EncoderSlot;

impl EncoderSlot {
    fn acquire() -> Option<Self> {
        if LIVE_ENCODERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
            > MAX_SCREENSHOT_ENCODERS
        {
            LIVE_ENCODERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        Some(Self)
    }
}

impl Drop for EncoderSlot {
    fn drop(&mut self) {
        LIVE_ENCODERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A screenshot file the portal has been given the name of, and whether its
/// writer is finished with it.
struct ScreenshotTemp {
    path: std::path::PathBuf,
    /// When the writer let go of the name — the finished PNG published over
    /// the reservation, or the attempt given up on. `None` while it still
    /// holds it: the grace window has not started, and the entry is not a
    /// candidate for the tick.
    ///
    /// Stamped from the publish rather than from the reservation because the
    /// two are different moments: the name is reserved on this thread, and the
    /// PNG is encoded and renamed over it on another, which is tens to
    /// hundreds of milliseconds for a full screen and, on a loaded machine or
    /// a writer that stalls, can outlast the grace window. Counting from the
    /// reservation reaped the name out from under the writer, which then
    /// renamed its PNG into place with nothing tracking it: the file lived for
    /// the rest of the session.
    published: Option<std::time::Instant>,
}

/// The screenshot files handed to the portal and not yet taken back.
///
/// See [`ScreenshotTemp`] for what the clock runs on and `reap_screenshot_temps`
/// for the sweep.
pub(crate) struct ScreenshotTemps {
    entries: Vec<ScreenshotTemp>,
    /// One message per writer thread that is finished with its reservation.
    /// The housekeeping tick drains this, which is where a publish is stamped.
    publisher: std::sync::mpsc::Sender<std::path::PathBuf>,
    published: std::sync::mpsc::Receiver<std::path::PathBuf>,
}

impl ScreenshotTemps {
    pub(crate) fn new() -> Self {
        let (publisher, published) = std::sync::mpsc::channel();
        Self {
            entries: Vec::new(),
            publisher,
            published,
        }
    }

    /// Track `path` from now on, and hand back the claim the writer holds.
    ///
    /// The name is written down here, on this thread, rather than in the
    /// thread that writes it, so the tick can take it back whichever way the
    /// write goes; [`ScreenshotPublish`] is what says the thread is done.
    fn reserve(&mut self, path: std::path::PathBuf) -> ScreenshotPublish {
        self.entries.push(ScreenshotTemp {
            path: path.clone(),
            published: None,
        });
        ScreenshotPublish {
            publisher: self.publisher.clone(),
            path,
        }
    }

    /// Take back the files whose grace window has passed.
    ///
    /// The portal reply is a URI, and nothing tells this end when the client
    /// has finished reading the file it names — so a grace period stands in
    /// for the answer, and the file goes once it has passed. Without this
    /// every screenshot ever taken lived for the rest of the session; under
    /// the runtime directory they are private, but they are still disk.
    fn reap(&mut self, grace: std::time::Duration) {
        // A publish that landed since the last tick starts its window now:
        // only the writer thread knows when it stopped needing the name.
        while let Ok(path) = self.published.try_recv() {
            if let Some(entry) = self.entries.iter_mut().find(|entry| entry.path == path) {
                entry.published.get_or_insert_with(std::time::Instant::now);
            }
        }
        self.entries.retain(|entry| {
            // Still being written: the name is the writer's until it says
            // otherwise, however long the reservation has stood. Bounded by
            // the encoder budget — a writer that never finishes holds one of
            // `MAX_SCREENSHOT_ENCODERS` slots, so these cannot pile up.
            let Some(published) = entry.published else {
                return true;
            };
            if published.elapsed() < grace {
                return true;
            }
            // Only a regular file still sitting in the screenshot directory
            // is taken back: a handed-out name replaced by a symlink in the
            // grace window must not be followed out of the tree by an
            // unconditional remove, and a path that has wandered out of the
            // directory is not this tick's to delete. See
            // `crate::screenshot::screenshot_path_is_reapable`. Already gone
            // is gone; anything else — a directory swapped for something odd,
            // a filesystem objecting — is said once and not retried: keeping
            // the entry would mean saying it again every second for the life
            // of the session.
            match crate::screenshot::remove_screenshot_file(&entry.path) {
                Ok(()) => false,
                Err(e) => {
                    tracing::warn!(
                        "could not take back the screenshot at {}: {e}",
                        entry.path.display()
                    );
                    false
                }
            }
        });
    }
}

/// Says that the writer holding it is finished with a screenshot reservation.
///
/// Sent on drop: at the end of the write, on a failed attempt, when the thread
/// could not be spawned — and on a panic too, so a writer that unwinds does
/// not pin its entry, and with it the file, for the session. The send is what
/// [`ScreenshotTemps::reap`] turns into the start of the grace window; a
/// receiver that is gone means the state is going, and there is nothing left
/// to tell.
struct ScreenshotPublish {
    publisher: std::sync::mpsc::Sender<std::path::PathBuf>,
    path: std::path::PathBuf,
}

impl Drop for ScreenshotPublish {
    fn drop(&mut self) {
        let _ = self.publisher.send(self.path.clone());
    }
}

/// The source size an image-copy frame negotiated when it was queued.
///
/// For an output that is the transformed current mode; for a window its
/// live space geometry. `None` when the source has no current size — the
/// window is gone or not capturable, or the output has no mode — which the
/// serve path reads as "nothing was recorded" and does not gate on.
pub(crate) fn capture_expected_size(
    state: &ViewportState,
    target: &CaptureTarget,
) -> Option<smithay::utils::Size<i32, smithay::utils::Physical>> {
    match target {
        CaptureTarget::Output(output) => output
            .current_mode()
            .map(|mode| output.current_transform().transform_size(mode.size)),
        CaptureTarget::Window(id) => state
            .window_capture_geometry(*id)
            .map(|geometry| (geometry.size.w, geometry.size.h).into()),
    }
}

/// The windows on the desk as one pointer event's hit tests see them: front
/// to back, with the space location, popup-inclusive bounding box and view
/// scale/clip already resolved.
///
/// Pointer motion used to walk the whole stack three or four times per event
/// (`surface_under` at the old and new point, `window_under`, and the
/// follow-mouse checks), and every walk called `Space::element_location` /
/// `element_bbox` per window — each a linear scan of the whole Space — and
/// `Window::bbox_with_popups` again each time. Resolving the stack once here
/// lets every query in the event read the same entries.
pub(crate) struct HitStack {
    windows: Vec<HitWindow>,
}

struct HitWindow {
    window: smithay::desktop::Window,
    location: Point<i32, Logical>,
    bbox: Rectangle<i32, Logical>,
    scale: f64,
    clip: Option<viewport_ipc::Box>,
}

impl HitStack {
    /// The popup-inclusive space bounding box recorded for `window`, if it is
    /// still in the stack this event built.
    pub(crate) fn bbox_of(
        &self,
        window: &smithay::desktop::Window,
    ) -> Option<Rectangle<i32, Logical>> {
        self.windows
            .iter()
            .find(|entry| &entry.window == window)
            .map(|entry| entry.bbox)
    }
}

impl ViewportState {
    /// Resolve the window stack once for a pointer event's hit tests.
    pub(crate) fn hit_stack(&self) -> HitStack {
        let mut windows = Vec::new();
        for window in self.space.elements().rev() {
            let Some(location) = self.space.element_location(window) else {
                continue;
            };
            let (scale, clip) = self.view_scale_clip(window);
            let origin = window.geometry().loc;
            // What `Space::element_bbox` answers for a Window: the
            // popup-inclusive bbox shifted to where the space places it.
            let mut bbox = window.bbox_with_popups();
            bbox.loc += location - origin;
            windows.push(HitWindow {
                window: window.clone(),
                location,
                bbox,
                scale,
                clip,
            });
        }
        HitStack { windows }
    }

    /// Whether a capture is waiting for pixels this compositor still has to
    /// composite and read back.
    ///
    /// Cheap on purpose: this is asked once per explicit-acquire commit, which
    /// a client painting in IMMEDIATE mode makes thousands of times a second.
    pub fn capture_wants_fences_blocked(&self) -> bool {
        !self.casts.is_empty()
            || !self.pending_copies.is_empty()
            || !self.pending_capture_frames.is_empty()
            || !self.pending_screenshots.is_empty()
    }

    /// Whether capture work may run now, or has to wait for a carried fence.
    ///
    /// A capture readback (`read_output_pixels_with`, `render_*_into`) waits on the
    /// renderer's shared queue from this thread. A client acquire point that
    /// was carried rather than blocked may already be ahead of that queue
    /// entry, and waiting on it here would freeze input and every output until
    /// the client caught up. So while capture is active, any carried point
    /// that has not signalled holds capture back for this pass.
    ///
    /// With nothing waiting on pixels this is true without touching the map.
    /// Otherwise entries that have signalled are dropped, and if one is still
    /// outstanding a single one-shot retry is armed; false means "skip capture
    /// now", while the caller still renders the output.
    pub fn capture_service_ready(&mut self) -> bool {
        if !self.capture_wants_fences_blocked() {
            return true;
        }

        self.carried_acquire_points.retain(|_surface, point| {
            match point.timeline().query_signalled_point() {
                // A timeline only moves forward: latest >= point means this
                // fence has signalled.
                Ok(latest) if latest >= point.point() => false,
                Ok(_) => true,
                Err(e) => {
                    tracing::debug!(
                        "capture: dropping an acquire point that cannot be queried: {e}"
                    );
                    false
                }
            }
        });
        if self.carried_acquire_points.is_empty() {
            return true;
        }

        // The deadline is the other way out of this gate. The retry above
        // wakes the loop a frame at a time for a fence that does signal;
        // without an expiry, one that never will signs the same refusal on
        // every pass and holds every queued copy — and the capture pool —
        // for the session. Expire the overdue queues here, on the render
        // path that meets the stall, rather than leaving the answers to the
        // housekeeping tick alone: the tick re-expires the same entries, so
        // a tick that races this one finds them already answered and does
        // nothing twice.
        let now = std::time::Instant::now();
        let mut expired_copies = 0usize;
        self.pending_copies.retain(|copy| {
            if now.saturating_duration_since(copy.queued_at) >= CAPTURE_QUEUE_TIMEOUT {
                if copy.frame.is_alive() {
                    // Said rather than dropped in silence: the client is
                    // waiting on `ready` and this is the protocol's word
                    // for "this copy will not be served".
                    copy.frame.failed();
                }
                expired_copies += 1;
                false
            } else {
                true
            }
        });
        let mut expired_frames = 0usize;
        let mut live_frames = Vec::with_capacity(self.pending_capture_frames.len());
        for pending in std::mem::take(&mut self.pending_capture_frames) {
            if now.saturating_duration_since(pending.queued_at) >= CAPTURE_QUEUE_TIMEOUT {
                // `Unknown`, not `Stopped`: the source is still there; it
                // is the wait that ran out, and the client may retry.
                pending.frame.fail(
                    smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                );
                expired_frames += 1;
            } else {
                live_frames.push(pending);
            }
        }
        self.pending_capture_frames = live_frames;
        if expired_copies > 0 || expired_frames > 0 {
            tracing::warn!(
                "capture: expired {expired_copies} screencopy request(s) and \
                 {expired_frames} image-capture frame(s) that waited \
                 {CAPTURE_QUEUE_TIMEOUT:?} behind a fence that never signalled"
            );
            // Answering the expired entries may have drained the queues;
            // if nothing is left waiting on pixels the gate is open again
            // for this pass.
            if !self.capture_wants_fences_blocked() {
                return true;
            }
        }

        self.arm_capture_retry();
        false
    }

    /// Wake the loop once, a frame from now, to try capture again.
    ///
    /// A gate that refuses capture also skips the pass that would have
    /// serviced it, and a still desktop has no reason to render again. This is
    /// what brings the retry around; the bool keeps one render that services
    /// many outputs from arming one timer per output.
    fn arm_capture_retry(&mut self) {
        self.arm_retry_for(self.frame_interval());
    }

    /// Ask for a pass that can take another screenshot request.
    ///
    /// The one-shot wakeup above is paced for the fence gate, which waits for
    /// the next frame. A screenshot waiting for a slot waits for a writer
    /// thread to finish encoding instead — tens of milliseconds, not one —
    /// and asking for a frame every frame until then would redraw the whole
    /// desktop for nothing. A hundred milliseconds drains a burst in a
    /// handful of passes and costs ten redraws a second in the worst case, a
    /// writer that never returns. Well inside `SCREENSHOT_TIMEOUT` either
    /// way, and the same timer carries it: whichever of the two asks first
    /// sets the flag and the earlier wakeup serves both.
    fn arm_screenshot_retry(&mut self) {
        let delay = self
            .frame_interval()
            .max(std::time::Duration::from_millis(100));
        self.arm_retry_for(delay);
    }

    /// Wake the loop once, after `delay`, to try capture again.
    fn arm_retry_for(&mut self, delay: std::time::Duration) {
        if self.capture_retry_armed {
            return;
        }

        let timer = smithay::reexports::calloop::timer::Timer::from_duration(delay);
        let inserted = self
            .loop_handle
            .insert_source(timer, |_, _, state: &mut Self| {
                state.capture_retry_armed = false;
                state.needs_render = true;
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            });
        match inserted {
            Ok(_) => self.capture_retry_armed = true,
            Err(e) => tracing::warn!("capture service retry: {e}"),
        }
    }

    /// Forget every explicit `view.capture` answer and re-derive the
    /// conservative one.
    ///
    /// Called when a shell is lost — its process died, or the embedded web
    /// process did. An answer is only worth anything while the thing that gave
    /// it is around to give another: the shell re-resolves `view.capture` on
    /// every change that matters, and with the shell gone nothing would
    /// re-resolve a window whose title or app id later comes to match a
    /// `capture: false` rule. Dropping back to `initially_allows_capture`
    /// restores the fail-closed answer for every window the shell had spoken
    /// for, until a shell comes back and speaks again. A grant made by hand
    /// with `viewport msg -t view.capture` is forgotten here too, on purpose:
    /// this is the safe direction, and the message can simply be sent again.
    ///
    /// Every resolved window is dropped, not only those on a lost page's own
    /// outputs. Which page answered for a window is not tracked, and
    /// over-denying until the remaining shell next speaks is the side to err
    /// on.
    pub fn forget_capture_answers(&mut self) {
        let rules = self.config.rules.clone();
        let mut changed = false;
        for view in self.views.views_mut().filter(|view| view.capture_resolved) {
            view.capture_resolved = false;
            if view.capture_allowed
                && !crate::config::initially_allows_capture(
                    rules.as_ref(),
                    &view.app_id(),
                    &view.title(),
                    view.tag.as_deref(),
                )
            {
                view.capture_allowed = false;
                changed = true;
            }
        }
        if changed {
            // The redaction is drawn, not merely decided: a window that has to
            // go private now is one a frame already on screen still shows.
            self.needs_render = true;
        }
    }

    /// What the pointer is over.
    ///
    /// Falls through to nothing when no window is under it, which in the
    /// finished compositor means the shell's own buffer — that is the property
    /// that makes "click went to the titlebar" versus "click went to the app"
    /// need no geometry bookkeeping.
    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.surface_under_with(pos, None)
    }

    /// The same question against a stack one pointer event already resolved.
    pub(crate) fn surface_under_in(
        &self,
        pos: Point<f64, Logical>,
        stack: &HitStack,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.surface_under_with(pos, Some(stack))
    }

    fn surface_under_with(
        &self,
        pos: Point<f64, Logical>,
        stack: Option<&HitStack>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if self.locked {
            // Only the lock screen may be reached.
            //
            // An external locker's surface is focused explicitly when it
            // commits and is never picked by position, because there is
            // nothing else the pointer may touch. The shell's own lock screen
            // *is* picked by position, because it is an ordinary client
            // surface and this is the only way a finger reaches it — and it is
            // the whole point of drawing the lock screen here that a
            // touch-only desk can use it.
            //
            // Answered by `lock_screen_is_drawing` rather than by the mode
            // alone, which is the fail-closed half: a page that has not said
            // it drew the lock screen is not on screen either, and handing the
            // pointer to a surface nobody can see is a click landing on
            // whatever the page happens to be showing.
            //
            // Ownership, not the configured mode — the same rule `refocus_lock`
            // and `focus_lock_shell` state. A session configured for the
            // built-in screen can still be locked by an `ext-session-lock-v1`
            // locker, and asking the mode alone here routed that locker's
            // clicks and taps through to the shell page behind it.
            if self.lock_owned_by_shell && self.lock_screen_is_drawing() {
                return self.shell_under(pos);
            }
            return None;
        }
        if self.overview {
            // Every click belongs to the shell while it is drawing miniatures.
            return self.shell_under(pos);
        }
        // Layer surfaces first where they are in front, and last where they
        // are behind, so a launcher over a window takes the click and a
        // wallpaper client under one does not.
        let output = self
            .space
            .output_under(pos)
            .next()
            .cloned()
            .or_else(|| self.space.outputs().next().cloned());
        if let Some(above) = output
            .as_ref()
            .and_then(|output| self.layer_surface_under(output, pos, true))
        {
            return Some(above);
        }
        if crate::pointer::over_overlay(&self.shell_overlays.hits, pos) {
            // Shell overlays paint below top/overlay layer surfaces and above
            // windows. Hit testing follows that same stack.
            return self.shell_under(pos);
        }
        // Every window, topmost first, asked directly rather than through
        // `Space::element_under`.
        //
        // That helper finds a window whose own rectangle contains the point,
        // and a menu overflows the window that opened it — so a click on the
        // part of a Firefox menu hanging past the window edge found nothing
        // and went to whatever was behind, which is a menu that cannot be
        // used. `Window::surface_under` looks through the popups as well.
        //
        // Walked in place, back to front. This ran through a `Vec` of cloned
        // `Window`s built and thrown away on every call — and it is called
        // twice for every pointer motion, so a 1000Hz mouse cloned every
        // window on the desktop two thousand times a second to look at each of
        // them once. `Space::elements()` reverses on its own; nothing in the
        // loop touches the `Space` mutably, so there was never anything to
        // borrow around.
        //
        // The event's stack was resolved once (`hit_stack`): locations, bboxes
        // and view scale/clip come from the entries rather than a fresh
        // `Space` scan and `bbox_with_popups` walk per window per query.
        let owned = stack.is_none().then(|| self.hit_stack());
        let stack = stack.or(owned.as_ref()).expect("stack resolved");
        for entry in &stack.windows {
            let window = &entry.window;
            let location = entry.location;
            // The view's scale and clip, read once for the event's stack.
            let (scale, clip) = (entry.scale, entry.clip);
            // Completely empty clip (e.g. a column scrolled fully off-screen)
            // hides the window and its surface tree from hits.
            if clip.is_some_and(|c| c.width <= 0 || c.height <= 0) {
                continue;
            }
            // Where the surface is drawn, not where the window is mapped.
            //
            // A client with client-side decorations draws its shadows outside
            // the window: xdg_surface.geometry marks the real window inside a
            // larger surface, and its origin is frequently negative. The map
            // location is the window's, so surface-local coordinates have to
            // start from the surface's — which is what `Space::element_under`
            // returns and what reading the map location instead got wrong, by
            // exactly the width of the shadow.
            // And not the part of it that is merely drawn smaller than it is.
            // The client was never resized, so the coordinates it is asked
            // about are its own; without this a click on a window at 0.5 lands
            // at twice its distance from the corner, which is a pointer that
            // works in the top-left of a window and misses by more the further
            // across it you go.
            let unscaled = self.unscaled_with(window, pos, scale);
            let render_location = location - window.geometry().loc;
            // Popups are drawn unclipped over the window's hole (`render.rs`),
            // so a menu extending past `view.clip` remains clickable via
            // `POPUP | SUBSURFACE` even where the toplevel itself is cropped.
            let clipped =
                clip.is_some_and(|c| !crate::views::clip_covers(c, unscaled.x, unscaled.y));
            let surface_type = if clipped {
                WindowSurfaceType::POPUP | WindowSurfaceType::SUBSURFACE
            } else {
                WindowSurfaceType::ALL
            };
            if let Some((surface, at)) =
                window.surface_under(unscaled - render_location.to_f64(), surface_type)
            {
                // What comes back is not the surface's origin, it is whatever
                // makes the *subtraction* right.
                //
                // The pointer works the surface-local position out by taking
                // this away from the real pointer position, and the real
                // pointer position is in screen coordinates while the point
                // the client should be told about is in its own. Returning the
                // surface's actual origin mixes the two: the window is found
                // correctly and then handed a coordinate off by the whole
                // scale error, which is zero at the window's corner and grows
                // across it — a client where the top-left works and nothing
                // else quite does.
                //
                // So the local point is worked out here, in the window's own
                // coordinates where it means something, and what is returned
                // is the position that yields it. At 1.0 this is exactly
                // `at + render_location`, which is what it always was.
                let local = unscaled - render_location.to_f64() - at.to_f64();
                return Some((surface, pos - local));
            }
        }
        output
            .as_ref()
            .and_then(|output| self.layer_surface_under(output, pos, false))
            .or_else(|| self.shell_under(pos))
    }

    /// Topmost layer surface hit at `pos`, together with its root `WlSurface`
    /// and declared `KeyboardInteractivity`.
    ///
    /// When `above` is true, searches `Layer::Overlay | Layer::Top`; when
    /// false, searches `Layer::Bottom | Layer::Background`.
    pub(crate) fn layer_hit_at(
        &self,
        pos: Point<f64, Logical>,
        above: bool,
    ) -> Option<(
        WlSurface,
        smithay::wayland::shell::wlr_layer::KeyboardInteractivity,
    )> {
        use smithay::wayland::shell::wlr_layer::Layer;

        let output = self
            .space
            .output_under(pos)
            .next()
            .cloned()
            .or_else(|| self.space.outputs().next().cloned())?;
        let output_geometry = self.space.output_geometry(&output).unwrap_or_default();
        let map = smithay::desktop::layer_map_for_output(&output);
        let mut best = None;
        for (mapped_at, layer) in map
            .layers()
            .enumerate()
            .filter(|(_, layer)| matches!(layer.layer(), Layer::Overlay | Layer::Top) == above)
        {
            let Some(layer_geometry) = map.layer_geometry(layer) else {
                continue;
            };
            let at = layer_geometry.loc.to_f64() + output_geometry.loc.to_f64();
            if layer
                .surface_under(pos - at, WindowSurfaceType::ALL)
                .is_none()
            {
                continue;
            }
            let policy = crate::layer::policy(layer, &self.layer_rules);
            let key = (layer.layer(), policy.z_index, mapped_at);
            if best
                .as_ref()
                .is_none_or(|(best_key, _, _)| crate::layer::stacking_order(key, *best_key).is_lt())
            {
                best = Some((
                    key,
                    layer.wl_surface().clone(),
                    layer.cached_state().keyboard_interactivity,
                ));
            }
        }
        best.map(|(_, surface, interactivity)| (surface, interactivity))
    }

    fn layer_surface_under(
        &self,
        output: &Output,
        pos: Point<f64, Logical>,
        above: bool,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        use smithay::wayland::shell::wlr_layer::Layer;

        let output_geometry = self.space.output_geometry(output).unwrap_or_default();
        let map = smithay::desktop::layer_map_for_output(output);
        let mut best = None;
        for (mapped_at, layer) in map
            .layers()
            .enumerate()
            .filter(|(_, layer)| matches!(layer.layer(), Layer::Overlay | Layer::Top) == above)
        {
            let Some(layer_geometry) = map.layer_geometry(layer) else {
                continue;
            };
            let at = layer_geometry.loc.to_f64() + output_geometry.loc.to_f64();
            let Some((surface, offset)) = layer.surface_under(pos - at, WindowSurfaceType::ALL)
            else {
                continue;
            };
            let policy = crate::layer::policy(layer, &self.layer_rules);
            let key = (layer.layer(), policy.z_index, mapped_at);
            if best
                .as_ref()
                .is_none_or(|(best_key, _, _)| crate::layer::stacking_order(key, *best_key).is_lt())
            {
                best = Some((key, surface, offset.to_f64() + at));
            }
        }
        best.map(|(_, surface, offset)| (surface, offset))
    }

    /// The topmost window at a point, skipping the parts cropped away.
    ///
    /// `Space::element_under` answers from the mapped rectangles alone, which
    /// on a scrolled strip includes columns that are on a monitor without
    /// being drawn there — see `clipped_out`. Clicking through to whatever is
    /// really underneath is what this adds.
    pub fn window_under(&self, pos: Point<f64, Logical>) -> Option<smithay::desktop::Window> {
        let stack = self.hit_stack();
        self.window_under_in(pos, &stack)
    }

    /// The same question against a stack one pointer event already resolved.
    pub(crate) fn window_under_in(
        &self,
        pos: Point<f64, Logical>,
        stack: &HitStack,
    ) -> Option<smithay::desktop::Window> {
        use smithay::desktop::space::SpaceElement;

        // Otherwise as `Space::element_under`: the bounding box rather than the
        // window's own rectangle, so a client's shadow is still part of it, and
        // then the input region, so the parts it says are not clickable are not.
        for entry in &stack.windows {
            let window = &entry.window;
            let (scale, clip) = (entry.scale, entry.clip);
            if self.clipped_out_with(window, pos, scale, clip) {
                continue;
            }
            // In the window's own coordinates, so that a window merely
            // drawn smaller is tested against the space it actually
            // covers. The bounding box is the full size the `Space` holds
            // it at; against the raw pointer position it claims the screen
            // around a thumbnail as well as the thumbnail.
            let pos = self.unscaled_with(window, pos, scale);
            if !entry.bbox.to_f64().contains(pos) {
                continue;
            }
            // Where the surface is drawn, not where the window is mapped —
            // the same correction `surface_under` makes below.
            let render_location = entry.location - window.geometry().loc;
            if window.is_in_input_region(&(pos - render_location.to_f64())) {
                return Some(window.clone());
            }
        }
        None
    }

    /// Whether a point falls on the part of a window that is cropped away.
    ///
    /// The shell scrolls a strip by moving its columns, not by hiding them: a
    /// column scrolled off the left of one monitor keeps a rectangle, and that
    /// rectangle lands on the monitor beside it. Nothing of it is *drawn*
    /// there — `view.layout` carries a clip and the renderer crops the surface
    /// to it — but the window is still mapped in the `Space` at its full size,
    /// so every hit test found it. With the second monitor scrolled a few
    /// columns along, clicking a window on the first monitor focused an
    /// invisible column of the second instead, and the strip scrolled back to
    /// it: the click had gone to a window that is not on that screen.
    ///
    /// So the clip bounds input as well as drawing. The two have to agree —
    /// what is not on the screen cannot be clicked — and the clip is the only
    /// thing that knows where a window really is.
    /// The scale the shell asked this window to be drawn at and the clip it
    /// gave it, read from the view once.
    ///
    /// `clipped_out` and `unscaled` are each called per window per hit test,
    /// and each looked the view up again — three index lookups per window per
    /// pointer motion for two values that are the same for all three. 1.0 and
    /// no clip for a window with no view yet, and for a scale that is not a
    /// positive finite number.
    fn view_scale_clip(
        &self,
        window: &smithay::desktop::Window,
    ) -> (f64, Option<viewport_ipc::Box>) {
        use smithay::wayland::seat::WaylandFocus as _;

        let Some(view) = window
            .wl_surface()
            .as_deref()
            .and_then(|surface| self.views.find_by_surface(surface))
        else {
            return (1.0, None);
        };
        let scale = if view.scale.is_finite() && view.scale > 0.0 {
            view.scale
        } else {
            1.0
        };
        (scale, view.clip)
    }

    /// A point on the screen, in the coordinates of a window drawn smaller than
    /// it is.
    ///
    /// A shrunken window is a client that has not been resized: it is painted
    /// at its own size and the renderer scales the result about the window's
    /// top-left corner (`WindowFrame::origin`, and `RescaleRenderElement` in
    /// render.rs). The `Space` still holds it at full size, because that is
    /// what it is — so every hit test asked "which window is under the
    /// pointer" of a layout drawn at one scale and stored at another, and got
    /// an answer for a window that is not what anybody can see.
    ///
    /// Undoing the scale about the same corner is the whole correction. It is
    /// identity at 1.0, which is every window in every layout that does not
    /// shrink one, so the arithmetic is skipped rather than rounded through.
    ///
    /// The corner is `element_geometry().loc`: the window's own top-left, not
    /// the surface's — a client drawing its shadows outside its geometry starts
    /// its surface some pixels up and left of the window, and scaling about
    /// *that* is what leaves a strip of window hanging outside the box the
    /// shell drew. The renderer picks the same corner for the same reason.
    pub fn unscaled(
        &self,
        window: &smithay::desktop::Window,
        pos: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let (scale, _) = self.view_scale_clip(window);
        self.unscaled_with(window, pos, scale)
    }

    /// [`Self::unscaled`] with the scale already resolved.
    fn unscaled_with(
        &self,
        window: &smithay::desktop::Window,
        pos: Point<f64, Logical>,
        scale: f64,
    ) -> Point<f64, Logical> {
        if (scale - 1.0).abs() < f64::EPSILON {
            return pos;
        }
        let Some(origin) = self
            .space
            .element_geometry(window)
            .map(|geometry| geometry.loc)
        else {
            return pos;
        };
        unscale_about(origin.to_f64(), pos, scale)
    }

    pub fn clipped_out(&self, window: &smithay::desktop::Window, pos: Point<f64, Logical>) -> bool {
        let (scale, clip) = self.view_scale_clip(window);
        self.clipped_out_with(window, pos, scale, clip)
    }

    /// [`Self::clipped_out`] with the scale and clip already resolved.
    fn clipped_out_with(
        &self,
        window: &smithay::desktop::Window,
        pos: Point<f64, Logical>,
        scale: f64,
        clip: Option<viewport_ipc::Box>,
    ) -> bool {
        let Some(clip) = clip else {
            // No clip means nothing was cropped: the whole window is on
            // screen, which is every window on an unscrolled workspace.
            return false;
        };
        /* The clip is in the window's own coordinates — the shell divides the
        thumbnail scale back out before sending it — so a point on a shrunken
        window has to come back the same way before it is compared. */
        let pos = self.unscaled_with(window, pos, scale);
        !crate::views::clip_covers(clip, pos.x, pos.y)
    }

    /// The shell's own surface at a point, for the out-of-process backend.
    ///
    /// This is the whole of its input handling. Where the WPE backend answers
    /// `None` — "the pointer is on the shell, so tell the engine directly" —
    /// this answers with a surface, and the pointer and keyboard take it from
    /// there exactly as they would for any other client. A click on a titlebar
    /// the shell drew is a `wl_pointer.button` on the shell's surface.
    ///
    /// One buffer across the whole layout, mapped at the layout's origin, so a
    /// position in layout coordinates is already surface-local.
    fn shell_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        // Where the *surface* is, not where the pointer is: smithay subtracts
        // this from the pointer's position to get the surface-local
        // coordinate. Returning the pointer's own position made every click
        // arrive at (0, 0) — the top-left corner of the page, whatever had
        // been aimed at — which is why nothing the shell drew could be
        // clicked.
        //
        // The corner of whichever page is under the pointer, not the layout's
        // origin: a desktop on its own is mapped at the origin and the two are
        // the same, and a `--url` page on the second monitor is not.
        self.shell_at(pos)
    }

    /// Advertise linux-dmabuf, with the formats this renderer can import.
    ///
    /// After the backend, not before: the format list is the renderer's, and a
    /// global advertising formats nobody can import is worse than none — the
    /// client picks one, hands over a buffer, and finds out at the first frame.
    ///
    /// The feedback names the render node, which is how a client knows which
    /// GPU to allocate on when there is more than one.
    pub fn advertise_dmabuf(
        &mut self,
        render_node: Option<u64>,
        formats: Vec<smithay::backend::allocator::Format>,
    ) {
        if formats.is_empty() {
            tracing::warn!("the renderer imports no dmabuf format; not advertising linux-dmabuf");
            return;
        }
        let Some(node) = render_node else {
            tracing::warn!("no render node; not advertising linux-dmabuf");
            return;
        };

        // The table for a device with no per-output answer: this global's
        // default feedback, and the one a surface on an output whose plane
        // formats could not be read falls back to. See
        // [`crate::handlers::dmabuf::Table`].
        let count = formats.len();
        let Some(table) = crate::handlers::dmabuf::Table::for_device(node, &formats) else {
            // Unreachable past the check above, which is the only list
            // `for_device` refuses. Advertising nothing would be worse than
            // returning.
            return;
        };
        match table.build() {
            Ok(feedback) => {
                self.dmabuf_state
                    .create_global_with_default_feedback::<Self>(&self.display_handle, &feedback);
                tracing::info!("linux-dmabuf: {count} format/modifier pair(s)");
            }
            Err(e) => tracing::error!("could not build dmabuf feedback: {e}"),
        }
    }

    /// Copy every frame waiting on `output`, and answer its client.
    ///
    /// Generic over the renderer because the two backends have different ones
    /// and neither is reachable from where the request arrives: the nested
    /// backend's lives inside its event loop. A backend calls this while it
    /// holds its renderer, right after it has drawn.
    ///
    /// Composited fresh rather than read back from the scanout buffer: the
    /// front buffer holds whatever was last flipped, which for an idle screen
    /// is a frame of unknown age — for a screenshot that is the difference
    /// between the current desktop and one from a minute ago.
    ///
    /// Portal screenshots are served here too, before the screencopy queue is
    /// even looked at: they are a different protocol with no `pending_copies`
    /// entry of their own, so the early return below must not skip them. The
    /// call is a length check when nothing is waiting.
    pub fn service_screencopy<R, B>(&mut self, output: &Output, renderer: &mut R)
    where
        R: Renderer
            + Bind<B>
            + Offscreen<B>
            + ExportMem
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::ImportDma
            + crate::background_effect::BackgroundEffectRenderer,
        // Held between frames; see `capture_scratch`.
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        self.service_portal_screenshots::<R, B>(output, renderer);

        if self.pending_copies.is_empty() {
            return;
        }
        // Only this output's. A second monitor's copies wait for that monitor
        // to draw, which is where its renderer will be.
        let mut mine = Vec::new();
        self.pending_copies.retain(|copy| {
            if copy.output == *output {
                mine.push(copy.clone());
                false
            } else {
                true
            }
        });
        if mine.is_empty() {
            return;
        }

        // The mode the copies were frozen against may have changed since
        // they queued (a modeset or rotation between ask and serve). A copy
        // whose region no longer lies on the output would be read back from
        // the wrong pixels — or composed in full only to fail on the blit —
        // so it is failed from the stale rect, before any compositing.
        // `detail` names the size the check ran against so the log can tell
        // a modeset from a rotation.
        let mode_size = output
            .current_mode()
            .map(|mode| output.current_transform().transform_size(mode.size));
        let mut servable: Vec<PendingCopy> = Vec::with_capacity(mine.len());
        for copy in mine {
            let still_servable =
                mode_size.is_some_and(|size| capture_region_servable(copy.region, size));
            if !still_servable {
                if copy.frame.is_alive() {
                    tracing::warn!(
                        "screencopy of {} failed: its region {}x{} at ({},{}) no longer \
                         lies on the output's current mode ({mode_size:?})",
                        output.name(),
                        copy.region.size.w,
                        copy.region.size.h,
                        copy.region.loc.x,
                        copy.region.loc.y,
                    );
                    copy.frame.failed();
                }
                continue;
            }
            servable.push(copy);
        }
        if servable.is_empty() {
            return;
        }

        // One composite per service pass, shared by every queued copy on
        // this output: `frame_for` + `build_capture` are the full-screen
        // work, and two copies in one pass differ at most in the region and
        // in whether the pointer is drawn. Group by `overlay_cursor` so the
        // pointer variant is never shared across the line. The readback
        // itself stays per-copy — each copy has its own rect and its own
        // client buffer — but it reads from the one set of elements. A
        // client that has gone away between asking and being served is
        // ordinary (a screenshot tool killed mid-copy) and is skipped, as
        // before.
        let source = self.mirror_source(output);
        for overlay_cursor in [false, true] {
            let group: Vec<&PendingCopy> = servable
                .iter()
                .filter(|copy| copy.overlay_cursor == overlay_cursor && copy.frame.is_alive())
                .collect();
            if group.is_empty() {
                continue;
            }
            let mut frame = self.frame_for(&source);
            if !overlay_cursor {
                frame.cursor = crate::render::Cursor::Hidden;
            }
            let elements = crate::render::build_capture(&frame, renderer);
            tracing::debug!(
                "capture of {}: {} element(s), {} window(s), shell {}",
                output.name(),
                elements.len(),
                frame.windows.len(),
                if frame.shell.is_some() { "yes" } else { "no" }
            );
            let (size, _) = match mode_size {
                Some(size) => (size, ()),
                None => {
                    // Unreachable: an empty `servable` returned above and a
                    // copy only lands there with a mode. Kept total rather
                    // than unwrapped: a panic here is a compositor down.
                    for copy in group {
                        copy.frame.failed();
                    }
                    continue;
                }
            };
            for copy in group {
                let read_rect = smithay::utils::Rectangle::new(
                    (copy.region.loc.x, copy.region.loc.y).into(),
                    (copy.region.size.w, copy.region.size.h).into(),
                );
                let result = self.read_elements_pixels_with(
                    &elements,
                    ReadSpec {
                        render_size: size,
                        read_rect,
                        scale: output.current_scale().fractional_scale(),
                        what: "the copy",
                    },
                    renderer,
                    |pixels, pixel_size| blit_shm(&copy.buffer, pixels, pixel_size, "the copy"),
                );
                match result {
                    Ok(()) => crate::screencopy::finish(&copy.frame, copy.region, copy.with_damage),
                    Err(e) => {
                        tracing::warn!("screencopy failed: {e}");
                        copy.frame.failed();
                    }
                }
            }
        }
    }

    /// Serve pending portal screenshot requests on `output`.
    pub fn service_portal_screenshots<R, B>(&mut self, output: &Output, renderer: &mut R)
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        if self.pending_screenshots.is_empty() {
            return;
        }

        // Only this pass's share of the queue comes out of it: the budget of
        // live encoders at once, counted before the drain so an overflow
        // waits for a later pass instead of being failed by this one. The
        // rest stays queued — bounded by `MAX_PENDING_SCREENSHOTS` at the
        // door and expired at `SCREENSHOT_TIMEOUT` by the tick — and the
        // next pass that draws this output serves the next share. A pass
        // that took them all out would fail every one past the cap on the
        // spot, for a burst the queue admitted and the deadline could
        // still have served.
        let room = MAX_SCREENSHOT_ENCODERS
            .saturating_sub(LIVE_ENCODERS.load(std::sync::atomic::Ordering::Relaxed));
        if room == 0 {
            // Every encoder slot is held by an earlier request's writer
            // thread, and that thread cannot wake this loop when it finishes.
            // A desk at rest draws nothing more on its own, so the requests
            // left queued here would sit out `SCREENSHOT_TIMEOUT` and be
            // answered failed for want of a frame that a later pass would
            // have had room for. Ask for that pass instead; the retry timer
            // keeps one wakeup outstanding however many outputs skip here.
            if self.screenshot_waits_on_pass_of(output) {
                self.arm_screenshot_retry();
            }
            return;
        }
        let mut mine = Vec::new();
        let mut leftover = Vec::new();
        let mut ours_left = 0usize;
        for request in std::mem::take(&mut self.pending_screenshots) {
            let ours = self.screenshot_waits_on_pass(&request, output);
            // Locked or no longer servable at this serving moment: answer it
            // with the named failure rather than reading pixels back. The
            // read-back composites a locked session black (`render.rs`'s
            // capture arm) and would answer SUCCESS with a black PNG for a
            // request queued unlocked and serviced after the lock — the
            // exact leak the queue-time lock check exists to refuse. The
            // reply is the same named failure the queue-time check sends,
            // so the interface's `portal_response` reports it failed with
            // its reason, never cancelled.
            if ours && (self.locked || !self.screenshot_request_servable(&request)) {
                let _ = request.reply.try_send(Err(if self.locked {
                    "the session is locked".to_owned()
                } else {
                    "the output is no longer available for a screenshot".to_owned()
                }));
                continue;
            }
            if ours && mine.len() < room {
                mine.push(request);
            } else {
                if ours {
                    // This pass's share is full: the request is owed the
                    // next one, which nothing on a still desktop would draw.
                    // Counted so the tail can ask for it.
                    ours_left += 1;
                }
                leftover.push(request);
            }
        }
        self.pending_screenshots = leftover;

        // A slot barged between the count above and the acquire below puts
        // its request back on the front of the queue for the next pass
        // rather than failing it — see the acquire site.
        let mut requeued: Vec<crate::screenshot::PendingScreenshot> = Vec::new();
        for request in mine {
            let reply = request.reply.clone();
            // The budget here is the pass's share, counted before the drain
            // above; the slot itself is still taken before the pixels are
            // read, not after, so a request in this share never costs a
            // full-screen read-back it will not get to encode. A slot that
            // will not come — one taken between the count and now — requeues
            // the request for a later pass rather than failing it: the pass
            // that counted the room already owed it service, and the next
            // pass is what the tick's deadline leaves room for. See
            // `EncoderSlot`. (The `unspawned` clone below still carries this
            // reply after the spawn, so a failed spawn is answered there.)
            let Some(slot) = EncoderSlot::acquire() else {
                requeued.push(request);
                continue;
            };
            let mode = output
                .current_mode()
                .unwrap_or_else(|| smithay::output::Mode {
                    size: (1920, 1080).into(),
                    refresh: 60_000,
                });
            // The transform is part of the size: `read_output_pixels_with` renders
            // into `transform_size(mode.size)`, so a 90°/270° output has a
            // framebuffer the other way round. Asking to read back the
            // untransformed mode and encoding the result at that size is what
            // made a portal screenshot of a rotated monitor cropped on one
            // axis. `service_image_capture` already does this.
            let size = output.current_transform().transform_size(mode.size);
            let region = smithay::utils::Rectangle::new((0, 0).into(), size);
            match self.read_output_pixels_owned::<R, B>(output, region, true, renderer) {
                Ok(pixels) => {
                    // The encoding and the writing belong to nobody's frame:
                    // PNG over a full screen is tens of milliseconds at 1080p
                    // and rather more at 4K, and this runs between frames. A
                    // short-lived thread does both and answers the portal from
                    // there — once, whichever way it goes, because exactly one
                    // `try_send` sits on each path out of it.
                    //
                    // Named here rather than in the thread, so the path is
                    // written down for the housekeeping tick before anything
                    // can fail: the file is taken back either way. See
                    // `screenshot_temp_path` for why it lives where it does,
                    // and `reap_screenshot_temps` for how it leaves.
                    //
                    // The reservation is made here, on this thread, through
                    // `reserve_screenshot_path`: a name somebody else planted
                    // ahead of the pid+clock guess gets a `-2` suffix instead
                    // of failing the screenshot, and a directory that cannot
                    // be made (or is a symlink pre-planted at the leaf) is
                    // reported now rather than after a full-screen read-back
                    // has already been encoded. The writer thread then
                    // publishes the finished PNG over the reservation through
                    // `write_screenshot_file`, so a failed encode-and-write
                    // leaves no partial file under the final name.
                    let path =
                        match crate::screenshot::screenshot_temp_path().and_then(|candidate| {
                            let dir = candidate.parent().ok_or_else(|| {
                                format!(
                                    "screenshot path {} has no parent directory",
                                    candidate.display()
                                )
                            })?;
                            let name = candidate.file_name().ok_or_else(|| {
                                format!("screenshot path {} has no filename", candidate.display())
                            })?;
                            crate::screenshot::reserve_screenshot_path(
                                dir,
                                std::path::Path::new(name),
                            )
                        }) {
                            Ok(path) => path,
                            Err(e) => {
                                let _ = reply.try_send(Err(e));
                                continue;
                            }
                        };
                    // The tick tracks the name from here, on this thread, so
                    // it can be taken back whichever way the write goes. The
                    // claim travels into the writer: the reap grace counts
                    // from the publish it says, not from the reservation made
                    // a moment ago. See `ScreenshotTemps`.
                    let claim = self.screenshot_temps.reserve(path.clone());
                    let unspawned = reply.clone();
                    let spawned = std::thread::Builder::new()
                        .name("viewport-screenshot".to_owned())
                        .spawn(move || {
                            // Held, not used: the slot is the budget, and it
                            // goes back when this thread does. A spawn that
                            // fails drops the closure and with it the slot.
                            let _slot = slot;
                            // Released on the way out of this thread whichever
                            // way it goes — published, failed, or panicked —
                            // so the tick never has to guess that a slow write
                            // is over.
                            let _claim = claim;
                            // A buffer the encoder refuses is answered here
                            // rather than turned into a truncated file, and
                            // the reservation is taken back with it: nothing
                            // is going to publish over that name now, and the
                            // reaper's grace is for a file the portal was
                            // handed.
                            let png_bytes = match crate::icon::encode_png(
                                size.w as u32,
                                size.h as u32,
                                &pixels,
                            ) {
                                Ok(bytes) => bytes,
                                Err(e) => {
                                    let _ = crate::screenshot::remove_screenshot_file(&path);
                                    let _ = reply.try_send(Err(format!(
                                        "could not encode the screenshot: {e}"
                                    )));
                                    return;
                                }
                            };
                            // Published, not written in place: the bytes go
                            // to a private sibling temporary and are renamed
                            // over the reserved name, so a failed or partial
                            // write never leaves a truncated PNG behind under
                            // the name the portal is about to hand out. The
                            // reservation itself was made fail-if-exists,
                            // 0600, `O_NOFOLLOW` — see
                            // `reserve_screenshot_path`.
                            match crate::screenshot::write_screenshot_file(&path, &png_bytes) {
                                Ok(()) => {
                                    // A URI, escaped: the runtime directory
                                    // may hold a space, `#`, `%` or a byte
                                    // that is not UTF-8, and `display()`
                                    // pasted in raw made the file unopenable
                                    // while the reply still said success. See
                                    // `screenshot_uri`.
                                    let uri = crate::screenshot::screenshot_uri(&path);
                                    let _ = reply.try_send(Ok(uri));
                                }
                                Err(e) => {
                                    let _ = reply.try_send(Err(format!(
                                        "could not write screenshot file: {e}"
                                    )));
                                }
                            }
                        });
                    // A thread that would not start still leaves a request to
                    // answer, so the portal hears the failure rather than
                    // waiting on nothing.
                    if let Err(e) = spawned {
                        let _ = unspawned
                            .try_send(Err(format!("could not spawn the screenshot writer: {e}")));
                    }
                }
                Err(e) => {
                    let _ = reply.try_send(Err(e.to_string()));
                }
            }
        }
        if !requeued.is_empty() {
            // Ahead of the leftover it was drained from: it was queued first,
            // and the pass that counted room for it already owed it service.
            self.pending_screenshots.splice(0..0, requeued);
            // A desktop at rest would not draw again to give it that pass,
            // so ask for one — the same reason the capture retry arms a
            // timer. Without this the requeue would wait out the deadline
            // on a still screen.
            self.needs_render = true;
        }
        if ours_left > 0 {
            // Requests this pass had no room for, and the slot they are
            // waiting on belongs to a writer thread that cannot wake this
            // loop when it finishes. On a desk at rest nothing else draws, so
            // without this they would sit out `SCREENSHOT_TIMEOUT` and be
            // answered failed for want of a frame a later pass had room
            // for. Same retry the exhausted-budget arm above arms; the timer
            // keeps one outstanding across outputs and passes.
            self.arm_screenshot_retry();
        }
    }

    /// Take back the screenshot files that have been handed out long enough.
    ///
    /// The portal reply is a URI, and nothing tells this end when the client
    /// has finished reading the file it names — so a grace period stands in
    /// for the answer, and the file goes once it has passed. Without this
    /// every screenshot ever taken lived for the rest of the session; under
    /// the runtime directory they are private, but they are still disk.
    ///
    /// The window counts from the publish, not from the reservation; see
    /// `ScreenshotTemps`.
    ///
    /// The hidden temporaries each write publishes through are swept here
    /// too — see `crate::screenshot::remove_orphaned_screenshot_temps`.
    /// Nothing holds an entry for those, so a writer that died mid-publish
    /// is known only to the directory itself.
    pub fn reap_screenshot_temps(&mut self) {
        // Long enough for the portal to answer and the application to open
        // what it was handed, short enough that a session taking screenshots
        // in a loop does not pile up a minute of them.
        const GRACE: std::time::Duration = std::time::Duration::from_secs(60);
        self.screenshot_temps.reap(GRACE);
        // And the staging temporaries no entry in `screenshot_temps` ever
        // knew about. A writer killed between creating its `.tmp` sibling
        // and renaming it over the reserved name — a crashed compositor, a
        // process reaped mid-write — leaves a full-size PNG under a hidden
        // name that nothing else would ever collect, and the entries above
        // are keyed by the final names only. See
        // `remove_orphaned_screenshot_temps` for what it will not touch.
        crate::screenshot::remove_orphaned_screenshot_temps();
    }

    /// Drop screencopy requests that can no longer be served.
    ///
    /// `service_screencopy` runs only while the output each request names is
    /// being drawn, so an entry whose output has been unplugged or switched
    /// off since the ask — or whose asking client has died — is never reached
    /// by it, and sat here holding its `wl_buffer` and whatever shared memory
    /// is behind it for the rest of the session. This is the same sweep the
    /// housekeeping tick gives everything else that outlives its owner.
    ///
    /// The tick also ages requests out, exactly as it ages portal
    /// screenshots: an output that is drawn but cannot be serviced because
    /// a carried fence never signals (`capture_service_ready` holds it back)
    /// leaves every request behind it on the vector, each holding its
    /// client's buffer and blocking `release_capture_scratch`. Past
    /// [`CAPTURE_QUEUE_TIMEOUT`] the request is failed instead. The gate
    /// itself expires the same entries on the render path
    /// (`capture_service_ready`); whichever meets them first answers, and
    /// the other finds nothing left to answer twice.
    pub fn reap_pending_copies(&mut self) {
        if self.pending_copies.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        // An output that is still in the space can still be powered down:
        // udev skips a blanked screen before the service pass, so "in the
        // space" is not the same as "will be drawn".
        let live_outputs: Vec<Output> = self
            .space
            .outputs()
            .filter(|output| self.output_powered(output))
            .cloned()
            .collect();
        let before = self.pending_copies.len();
        let mut expired = 0usize;
        self.pending_copies.retain(|copy| {
            // The deadline first, for the same reason the portal sweep puts
            // it first: an expired request is dropped whatever its output
            // is doing, so the account below does not call it unservable.
            if now.saturating_duration_since(copy.queued_at) >= CAPTURE_QUEUE_TIMEOUT {
                if copy.frame.is_alive() {
                    copy.frame.failed();
                }
                expired += 1;
                return false;
            }
            if !copy.frame.is_alive() {
                return false;
            }
            if !live_outputs.iter().any(|other| other == &copy.output) {
                // The frame is still alive, so say why it will not be served:
                // dropping it in silence leaves the client waiting on `ready`
                // for ever, which is exactly the state this reaps.
                copy.frame.failed();
                return false;
            }
            true
        });
        if expired > 0 {
            tracing::warn!(
                "answered {expired} screencopy request(s) failed after {CAPTURE_QUEUE_TIMEOUT:?} without a frame"
            );
        }
        if self.pending_copies.len() + expired != before {
            tracing::debug!(
                "reaped {} screencopy request(s) whose output or client is gone",
                before - self.pending_copies.len() - expired
            );
        }
    }

    /// Live logical bounds for window capture when `id` is mapped, visible in
    /// the space, not minimized, and non-empty.
    pub(crate) fn window_capture_geometry(
        &self,
        id: u32,
    ) -> Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>> {
        let view = self.views.get(id)?;
        if !view.mapped || view.minimized {
            return None;
        }
        let geometry = self.space.element_geometry(&view.window)?;
        (geometry.size.w > 0 && geometry.size.h > 0).then_some(geometry)
    }

    /// Whether a render pass can still serve a queued image-copy frame.
    ///
    /// [`Self::service_image_capture`] runs once per output being drawn and
    /// serves a frame only on a pass for a screen its target is on. A window
    /// that is minimized, unmapped, has closed, or has no non-empty space
    /// geometry waits on no such pass; a powered-off output is skipped by the
    /// backend before its pass. Either way the frame has nowhere left to run.
    ///
    /// `pub(crate)` because `handlers/capture.rs` asks the same question at
    /// queue time: the answer a frame would get from the tick a second later
    /// is the answer it should get now, rather than being queued and pinned
    /// until then.
    pub(crate) fn capture_target_servable(&self, target: &CaptureTarget) -> bool {
        match target {
            CaptureTarget::Window(id) => {
                self.window_capture_geometry(*id).is_some()
                    && self
                        .space
                        .outputs()
                        .any(|output| self.output_powered(output) && self.window_is_on(*id, output))
            }
            CaptureTarget::Output(output) => {
                self.space.outputs().any(|other| other == output) && self.output_powered(output)
            }
        }
    }

    /// Drop image-capture frames that can no longer be served.
    ///
    /// [`Self::service_image_capture`] runs once per output and serves a frame
    /// only on a pass for a screen its target is on. A window that has since
    /// closed, a window that has been minimized, or an output that has been
    /// unplugged or powered off waits on no such pass — so the frame sat here
    /// holding the client's buffer for the rest of the session, the client
    /// waited for a `ready` that could never come, and `release_capture_scratch`
    /// refused to free the capture pool because the queue was non-empty.
    /// Failing the `Frame` is what the protocol asks for when a source goes
    /// away mid-capture.
    ///
    /// The tick ages frames out too, on the same deadline as screencopies
    /// ([`CAPTURE_QUEUE_TIMEOUT`]): a frame held behind a fence that never
    /// signals is still servable in principle, but nothing reaches it, and
    /// the answer it gets once the wait runs out is `Unknown` — the retryable
    /// kind — rather than `Stopped`, which promises the source is gone.
    pub fn reap_pending_capture_frames(&mut self) {
        // The housekeeping tick calls this every second, and the target check
        // below walks the output list; the queue being empty is the ordinary
        // case, so leave before any of that.
        if self.pending_capture_frames.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let before = self.pending_capture_frames.len();
        let mut expired = 0usize;
        let mut live = Vec::with_capacity(before);
        for pending in std::mem::take(&mut self.pending_capture_frames) {
            let PendingCaptureFrame {
                target,
                frame,
                queued_at,
                expected_size,
                client,
            } = pending;
            // The deadline first: a frame that has waited out its time is
            // dropped whatever its target is doing.
            if now.saturating_duration_since(queued_at) >= CAPTURE_QUEUE_TIMEOUT {
                frame.fail(
                    smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::Unknown,
                );
                expired += 1;
                continue;
            }
            // A frame held here pins the client's `wl_buffer` and keeps
            // `release_capture_scratch` from letting the capture pool go, so
            // neither can be held for a pass that will never come.
            if frame.has_failed() || !self.capture_target_servable(&target) {
                // Said rather than dropped in silence: `Frame`'s own `Drop`
                // would send `Unknown`, but a source going away is the
                // protocol's `Stopped`, and a client waiting on `ready`
                // deserves the right answer before it gives up.
                frame.fail(
                    smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::Stopped,
                );
            } else {
                live.push(PendingCaptureFrame {
                    target,
                    frame,
                    queued_at,
                    expected_size,
                    client,
                });
            }
        }
        self.pending_capture_frames = live;
        if expired > 0 {
            tracing::warn!(
                "answered {expired} image-capture frame(s) failed after {CAPTURE_QUEUE_TIMEOUT:?} without a frame"
            );
        }
        if self.pending_capture_frames.len() + expired != before {
            tracing::debug!(
                "reaped {} image-capture frame(s) whose source is gone",
                before - self.pending_capture_frames.len() - expired
            );
        }
    }

    /// Drop every pending screencopy for one output, telling their clients.
    ///
    /// The half of [`Self::reap_pending_copies`] that runs the moment an
    /// output goes away rather than a second later.
    ///
    /// `pub(crate)` rather than `pub(super)` because the heads leaving the
    /// desktop live outside this module — the DRM scan, the GPU-gone path,
    /// the virtual-output removal, disabling and mirroring each take their
    /// head out of the space and call this, so the copy is answered then
    /// rather than on the next housekeeping tick. See
    /// `drop_pending_screenshots_for`.
    pub(crate) fn drop_pending_copies_for(&mut self, output: &Output) {
        let before = self.pending_copies.len();
        self.pending_copies.retain(|copy| {
            if copy.output != *output {
                return true;
            }
            if copy.frame.is_alive() {
                // Said rather than dropped in silence: a client waiting on
                // `ready` for ever is the state all of this exists to prevent.
                copy.frame.failed();
            }
            false
        });
        if self.pending_copies.len() != before {
            tracing::debug!(
                "dropped {} screencopy request(s) for {}, which is off",
                before - self.pending_copies.len(),
                output.name()
            );
        }
    }

    /// Drop every pending image-copy frame a powered-off output was the only
    /// place to serve.
    ///
    /// The image-copy half of [`Self::drop_pending_copies_for`]. A window
    /// straddling this output may still be picked up by another screen's pass,
    /// so only frames no remaining output can serve are failed; the client is
    /// told `Stopped` rather than left waiting on a `ready` that no render
    /// pass will send.
    ///
    /// A window frame is not decided by which head it was on when that head
    /// has already left the space: the window is not the head's, and the shell
    /// re-lays-out a window the head was showing onto whatever remains. So the
    /// window arm answers only what no pass can ever serve — a desktop with no
    /// head left in it — and leaves the rest to the tick and to the surviving
    /// head's pass, exactly as leaving it to this drop would have.
    ///
    /// `pub(crate)` for the same reason `drop_pending_copies_for` is: the
    /// heads leaving the space live outside this module.
    pub(crate) fn drop_pending_capture_frames_for(&mut self, output: &Output) {
        if self.pending_capture_frames.is_empty() {
            return;
        }
        // The head has already left the space at every unplug, GPU-gone and
        // disable call site (the unmap comes first — see `finish_unplugged`),
        // so the space cannot say which windows were on it any more. It is
        // also not the question for a window: the shell re-lays-out one that
        // was on the head that left onto whatever remains, and that head's
        // pass serves the frame. What answers a window frame is whether any
        // pass is left that can serve it — the same rule the housekeeping
        // tick applies, asked here so the client does not sit out the tick
        // for it.
        let no_head_left = self.space.outputs().next().is_none();
        let before = self.pending_capture_frames.len();
        let mut live = Vec::with_capacity(before);
        for pending in std::mem::take(&mut self.pending_capture_frames) {
            let waited_on_output = match &pending.target {
                CaptureTarget::Output(frame_output) => frame_output == output,
                CaptureTarget::Window(id) => {
                    // Either this head is still in the space (the power-off
                    // path, which does not unmap) and the window is on it, or
                    // no head is left at all — and then no pass will ever
                    // draw the frame, wherever the shell would put the window.
                    no_head_left || self.window_is_on(*id, output)
                }
            };
            if waited_on_output && !self.capture_target_servable(&pending.target) {
                pending.frame.fail(
                    smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::Stopped,
                );
            } else {
                live.push(pending);
            }
        }
        self.pending_capture_frames = live;
        if self.pending_capture_frames.len() != before {
            tracing::debug!(
                "dropped {} image-capture frame(s) for {}, which is off",
                before - self.pending_capture_frames.len(),
                output.name()
            );
        }
    }

    /// Whether the serving pass for `output` is the one that will take
    /// `request` out of the queue.
    ///
    /// A request that named a head waits on that head's pass. One that named
    /// none is served by the first head in the space, and by no other, so it
    /// is that head's pass and nobody else's. Both the drain and the overflow
    /// retry ask this, so they cannot disagree about whose request is waiting
    /// — an output that armed a retry for a request it will never serve would
    /// spin the loop for as long as the screen that owns it is not drawn.
    fn screenshot_waits_on_pass(
        &self,
        request: &crate::screenshot::PendingScreenshot,
        output: &Output,
    ) -> bool {
        request.output.as_ref() == Some(output)
            || (request.output.is_none() && self.space.outputs().next() == Some(output))
    }

    /// Whether any queued request is waiting on the pass for `output`.
    ///
    /// The overflow answer in [`Self::service_portal_screenshots`] runs before
    /// the queue is drained, so it cannot ask per request it has already
    /// taken; this is the same predicate over the queue as it stands.
    fn screenshot_waits_on_pass_of(&self, output: &Output) -> bool {
        self.pending_screenshots
            .iter()
            .any(|request| self.screenshot_waits_on_pass(request, output))
    }

    /// Whether [`Self::service_portal_screenshots`] can still serve a request.
    ///
    /// The portal path here only names outputs — `service_portal_screenshots`
    /// has no window arm — so a window id would wait for a server this
    /// compositor does not have. A request that named no output is served by
    /// the first output in the space and by no other, which is the same first
    /// one that has to still exist and be powered for it to be answerable.
    ///
    /// The session being locked is the fourth leg: a request queued before
    /// the lock must not be served after it (see
    /// `service_portal_screenshots`'s own recheck, which sends the named
    /// failure rather than closing the channel), so it is unservable here
    /// too and the tick accounts it as dropped, never as served.
    fn screenshot_request_servable(&self, request: &crate::screenshot::PendingScreenshot) -> bool {
        if request.window_id.is_some() || self.locked {
            return false;
        }
        match &request.output {
            Some(output) => {
                self.space.outputs().any(|other| other == output) && self.output_powered(output)
            }
            None => self
                .space
                .outputs()
                .next()
                .is_some_and(|output| self.output_powered(output)),
        }
    }

    /// Drop portal screenshot requests that can no longer be served.
    ///
    /// `service_portal_screenshots` runs only while the output a request is
    /// waiting on is being drawn, so one whose output has been unplugged or
    /// powered off since it was queued is never reached by that pass and the
    /// application waits on the portal for the rest of the session. Dropping
    /// the request closes its reply channel, which the portal maps to a
    /// failed reply.
    ///
    /// The same tick ages requests out. A pass that is stalled rather than
    /// absent — a read-back that never returns — leaves every request behind
    /// it on the vector, and each one holds an application's open portal call;
    /// past [`crate::screenshot::SCREENSHOT_TIMEOUT`] the request is dropped
    /// instead, which is the answer `screenshot_request_servable` gives the
    /// requests whose output went away. The portal call has the same deadline
    /// of its own, so a compositor that has stopped ticking does not rely on
    /// this tick to end it.
    pub fn reap_pending_screenshots(&mut self) {
        if self.pending_screenshots.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let before = self.pending_screenshots.len();
        let mut expired = 0usize;
        let mut live = Vec::with_capacity(before);
        for request in std::mem::take(&mut self.pending_screenshots) {
            // The deadline first: a request that has waited out its time is
            // dropped whatever its output is doing, so the account below does
            // not call an expired request unservable.
            if request.has_expired(now) {
                expired += 1;
                continue;
            }
            if self.screenshot_request_servable(&request) {
                live.push(request);
            }
            // The rest are dropped, closing their reply channels.
        }
        self.pending_screenshots = live;
        if expired > 0 {
            tracing::warn!(
                "answered {} portal screenshot request(s) failed after {:?} without a frame",
                expired,
                crate::screenshot::SCREENSHOT_TIMEOUT
            );
        }
        if self.pending_screenshots.len() + expired != before {
            tracing::debug!(
                "reaped {} portal screenshot request(s) whose output is gone or off",
                before - self.pending_screenshots.len() - expired
            );
        }
    }

    /// Drop portal screenshot requests waiting on one output.
    ///
    /// A request that named no output is served by the first output in the
    /// space, so it follows that head rather than being tied to a name: when
    /// the head it was waiting on is unmapped the next one becomes first and
    /// the request waits on that one instead. Only a space left with no head
    /// in it has nothing to hand the request to, and that is the case this
    /// answers. Dropping the request closes its reply channel, which the
    /// portal maps to a failed reply — the same answer the client would get
    /// from a render that could not read the screen.
    ///
    /// `pub(crate)` rather than `pub(super)` because the heads leaving the
    /// desktop live outside this module: the DRM scan, the GPU-gone path and
    /// the virtual-output removal each take their head out of the space and
    /// call this, so the portal call is answered then rather than on the next
    /// housekeeping tick.
    pub(crate) fn drop_pending_screenshots_for(&mut self, output: &Output) {
        if self.pending_screenshots.is_empty() {
            return;
        }
        let before = self.pending_screenshots.len();
        self.pending_screenshots.retain(|request| {
            let waits_on_output = match &request.output {
                Some(named) => named == output,
                // Whichever head is first serves it, so the drop is this
                // head's business while it still is that first head (the
                // power-off path, which does not unmap) — and nobody's once
                // the space has no head left, which is the state the unmap
                // callers leave behind.
                None => match self.space.outputs().next() {
                    Some(first) => first == output,
                    None => true,
                },
            };
            !waits_on_output
        });
        if self.pending_screenshots.len() != before {
            tracing::debug!(
                "dropped {} portal screenshot request(s) for {}, which is off",
                before - self.pending_screenshots.len(),
                output.name()
            );
        }
    }

    /// Drop every pending portal screenshot request, for any output.
    ///
    /// A session-wide blank takes every output off at once, so the
    /// per-output [`Self::drop_pending_screenshots_for`] has nothing to key
    /// on: the request it waits on is whichever head happens to be first,
    /// and a blank strands all of them behind a serving pass that skips
    /// blanked outputs. Dropping closes the reply channel, which the portal
    /// maps to a failed reply — the same answer the tick would give a
    /// second later through `output_powered`, without making the caller
    /// wait out that second for news the blank already knows.
    pub(crate) fn drop_all_pending_screenshots(&mut self) {
        if self.pending_screenshots.is_empty() {
            return;
        }
        let before = self.pending_screenshots.len();
        self.pending_screenshots.clear();
        tracing::debug!("dropped {before} portal screenshot request(s) for a session-wide blank");
    }

    /// Serve every capture frame waiting on `output`.
    ///
    /// The same arrangement as screencopy: the copy happens where the renderer
    /// is, which is inside a backend, so the request only queues.
    pub fn service_image_capture<R, B>(&mut self, output: &Output, renderer: &mut R)
    where
        R: Renderer
            + Bind<B>
            + Bind<smithay::backend::allocator::dmabuf::Dmabuf>
            + Offscreen<B>
            + ExportMem
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::ImportDma
            + crate::background_effect::BackgroundEffectRenderer,
        // Held between frames; see `capture_scratch`.
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        if self.pending_capture_frames.is_empty() {
            return;
        }
        // A window's frame is served on the pass for a screen it is on, the
        // same rule the screencast path uses: this runs once per output and a
        // window has to be picked up by exactly one of those passes, or it is
        // either drawn twice or never.
        let mut mine = Vec::new();
        let mut rest = Vec::new();
        for pending in std::mem::take(&mut self.pending_capture_frames) {
            let ours = match &pending.target {
                CaptureTarget::Output(frame_output) => frame_output == output,
                CaptureTarget::Window(id) => self.window_is_on(*id, output),
            };
            if ours {
                mine.push(pending);
            } else {
                rest.push(pending);
            }
        }
        self.pending_capture_frames = rest;

        let mut windows = Vec::new();
        let mut outputs = Vec::new();
        for pending in mine {
            match &pending.target {
                CaptureTarget::Output(frame_output) => {
                    outputs.push((frame_output.clone(), pending))
                }
                CaptureTarget::Window(id) => windows.push((*id, pending)),
            }
        }

        for (id, pending) in windows {
            let frame = pending.frame;
            // The size the frame negotiated when it queued may no longer be
            // the window's size (a resize between ask and serve). Serving
            // anyway would composite a wrong-sized picture into a buffer
            // sized for the old one, so the frame fails its constraints
            // before anything is drawn.
            if !capture_expected_size_matches(
                pending.expected_size,
                self.window_capture_geometry(id)
                    .map(|geometry| (geometry.size.w, geometry.size.h).into()),
            ) {
                tracing::warn!(
                    "image capture of view {id} failed: the window's size changed since the frame was queued"
                );
                frame.fail(
                    smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
                );
                continue;
            }
            let buffer = frame.buffer();
            let result = match smithay::wayland::dmabuf::get_dmabuf(&buffer) {
                Ok(dmabuf) => self.render_window_into(id, dmabuf.clone(), renderer),
                Err(_) => self.copy_window_into::<R, B>(id, &buffer, renderer),
            };
            match result {
                Ok(()) => {
                    tracing::debug!("image capture: a frame of view {id}");
                    let now = monotonic_now();
                    // Normal, like an output: the window is drawn upright at
                    // its own size, and a window is not rotated by the screen
                    // it happens to be on, so telling a client the screen's
                    // transform would have it turn an already-upright picture.
                    frame.success(smithay::utils::Transform::Normal, None, now);
                }
                Err(e) => {
                    tracing::warn!("image capture of view {id} failed: {e}");
                    frame.fail(e.failure_reason());
                }
            }
        }

        for (frame_output, pending) in outputs {
            let frame = pending.frame;
            // The size recomputed here is the one the frame is served at;
            // if the output modeset or rotated since the frame queued, it
            // is no longer the size the client's buffer was negotiated for,
            // so the frame fails its constraints before the composite.
            let current_size = frame_output
                .current_mode()
                .map(|mode| frame_output.current_transform().transform_size(mode.size));
            if !capture_expected_size_matches(pending.expected_size, current_size) {
                tracing::warn!(
                    "image capture of {} failed: the output's mode changed since the frame was queued",
                    frame_output.name()
                );
                frame.fail(
                    smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints,
                );
                continue;
            }
            let size = current_size.unwrap_or_default();
            let region = smithay::utils::Rectangle::from_size((size.w, size.h).into());
            let buffer = frame.buffer();
            // The cursor is a separate session in this protocol — a client
            // that wants it asks for it — so the copy of the output has none
            // in it.
            //
            // A dmabuf is drawn into directly. That is the whole reason a
            // recorder wants this protocol: the shared-memory path reads every
            // pixel back across the bus for each frame, which is affordable
            // once for a screenshot and not sixty times a second for a video.
            let result = match smithay::wayland::dmabuf::get_dmabuf(&buffer) {
                Ok(dmabuf) => {
                    self.render_output_into(&frame_output, dmabuf.clone(), false, renderer)
                }
                Err(_) => {
                    self.copy_output_into::<R, B>(&frame_output, region, false, &buffer, renderer)
                }
            };
            match result {
                Ok(()) => {
                    // Debug, not info: a recorder asks sixty times a second.
                    tracing::debug!("image capture: a frame of {}", frame_output.name());
                    let now = monotonic_now();
                    // Normal, not the output's transform. Both paths that
                    // composite an output — `render_elements_into_dmabuf` for
                    // a dmabuf and `read_elements_pixels_with` for shared
                    // memory — render the frame at
                    // `transform_size(mode.size)` with `Transform::Normal`, so
                    // the pixels in the client's buffer are the picture the
                    // monitor shows, upright: the rotation is already in the
                    // size the frame was negotiated at, not left for the
                    // consumer. Reporting the output's transform here has the
                    // client turn a picture that was never turned — a rotated
                    // or flipped monitor came out of a recorder sideways or
                    // upside down.
                    //
                    // No damage: composited fresh, so the whole thing is new.
                    frame.success(smithay::utils::Transform::Normal, None, now);
                }
                Err(e) => {
                    tracing::warn!("image capture failed: {e}");
                    frame.fail(e.failure_reason());
                }
            }
        }
    }

    fn render_elements_into_dmabuf<R, E>(
        elements: &[E],
        size: smithay::utils::Size<i32, smithay::utils::Physical>,
        scale: f64,
        mut target: smithay::backend::allocator::dmabuf::Dmabuf,
        renderer: &mut R,
        what: &str,
    ) -> Result<(), CaptureError>
    where
        R: DmabufCaptureRenderer,
        E: smithay::backend::renderer::element::RenderElement<R>,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let mut framebuffer = renderer
            .bind(&mut target)
            .map_err(|e| CaptureError::Backend(format!("binding a {what} capture target: {e}")))?;
        let mut tracker = smithay::backend::renderer::damage::OutputDamageTracker::new(
            size,
            scale,
            smithay::utils::Transform::Normal,
        );
        let result = tracker
            .render_output(
                renderer,
                &mut framebuffer,
                0,
                elements,
                smithay::backend::renderer::Color32F::from([0.0, 0.0, 0.0, 1.0]),
            )
            .map_err(|e| CaptureError::Backend(format!("compositing {what}: {e:?}")))?;

        // Waited for, because nothing else will. Rendering returns once the
        // work is submitted, and a consumer handed the buffer the GPU is still
        // writing into reads whatever was there before.
        result.sync.wait().map_err(|e| {
            CaptureError::Backend(format!("waiting for {what} capture to finish: {e}"))
        })
    }

    fn read_elements_pixels_with<R, B, E, F>(
        &mut self,
        elements: &[E],
        spec: ReadSpec,
        renderer: &mut R,
        sink: F,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        E: smithay::backend::renderer::element::RenderElement<R>,
        F: FnOnce(
            &[u8],
            smithay::utils::Size<i32, smithay::utils::Physical>,
        ) -> Result<(), CaptureError>,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        // Allocated in the format it will be read back as, because a renderer
        // is entitled to refuse to convert while copying and the Vulkan one
        // does ("cannot convert DrmFourcc(AR24) to DrmFourcc(XR24)").
        let format = smithay::backend::allocator::Fourcc::Xrgb8888;
        let buffer_size: smithay::utils::Size<i32, smithay::utils::Buffer> =
            (spec.render_size.w, spec.render_size.h).into();
        let mut target: B = self.take_capture_target(renderer, format, buffer_size)?;

        let mapping = {
            let mut framebuffer = renderer
                .bind(&mut target)
                .map_err(|e| CaptureError::Backend(format!("binding {} target: {e}", spec.what)))?;
            let mut tracker = smithay::backend::renderer::damage::OutputDamageTracker::new(
                spec.render_size,
                spec.scale,
                smithay::utils::Transform::Normal,
            );
            tracker
                .render_output(
                    renderer,
                    &mut framebuffer,
                    0,
                    elements,
                    smithay::backend::renderer::Color32F::from([0.0, 0.0, 0.0, 1.0]),
                )
                .map_err(|e| CaptureError::Backend(format!("compositing {}: {e:?}", spec.what)))?;
            renderer
                .copy_framebuffer(&framebuffer, spec.read_rect, format)
                .map_err(|e| CaptureError::Backend(format!("reading {} back: {e}", spec.what)))?
        };
        let read_size: smithay::utils::Size<i32, smithay::utils::Physical> =
            (spec.read_rect.size.w, spec.read_rect.size.h).into();
        let result = {
            let pixels = renderer
                .map_texture(&mapping)
                .map_err(|e| CaptureError::Backend(format!("mapping {}: {e}", spec.what)))?;
            sink(pixels, read_size)
        };
        self.keep_capture_target(format, buffer_size, target);
        result
    }

    /// Composite an output straight into a buffer the client allocated.
    ///
    /// No readback: the frame is rendered where it is going to be read from,
    /// which is what makes recording at a screen's refresh rate possible at
    /// all.
    pub(super) fn render_output_into<R>(
        &mut self,
        output: &Output,
        target: smithay::backend::allocator::dmabuf::Dmabuf,
        overlay_cursor: bool,
        renderer: &mut R,
    ) -> Result<(), CaptureError>
    where
        R: DmabufCaptureRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let source = self.mirror_source(output);
        let mut frame = self.frame_for(&source);
        if !overlay_cursor {
            frame.cursor = crate::render::Cursor::Hidden;
        }

        let size = output
            .current_mode()
            .map(|mode| output.current_transform().transform_size(mode.size))
            .ok_or(CaptureError::Stopped("the output has no mode"))?;
        let elements = crate::render::build_capture(&frame, renderer);
        Self::render_elements_into_dmabuf(
            &elements,
            size,
            output.current_scale().fractional_scale(),
            target,
            renderer,
            "the client's output",
        )
    }

    /// Every monitor at once, as one picture of the desk.
    ///
    /// Built from each output's own frame rather than from a frame of its own:
    /// what belongs on a screen — which layer surfaces, which part of the
    /// shell, where the pointer is — is decided per output and there is no
    /// second answer for the desk. So each is worked out exactly as it is
    /// displayed and then moved into place, which also means a rotated monitor
    /// arrives rotated and a scaled one arrives at the desk's scale.
    ///
    /// The pointer comes out right for free: `cursor_for` draws it only on the
    /// output it is over, so exactly one of these frames carries it.
    fn desk_elements<R>(&mut self, renderer: &mut R) -> Result<DeskElements<R>, CaptureError>
    where
        R: CaptureRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        use smithay::backend::renderer::element::utils::{
            CropRenderElement, Relocate, RelocateRenderElement, RescaleRenderElement,
        };

        let (union, scale) = self
            .all_outputs_layout()
            .ok_or(CaptureError::Stopped("there are no monitors"))?;
        let size = self
            .desk_size()
            .ok_or(CaptureError::Stopped("there are no monitors"))?;

        // Collected first: building a frame needs the whole state, and the
        // space cannot be iterated across that.
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();

        let mut elements: Vec<DeskElement<R>> = Vec::new();
        let mut effects = crate::background_effect::BackgroundEffectBudget::default();
        for output in outputs {
            let Some(geometry) = self.space.output_geometry(&output) else {
                continue;
            };
            let frame = self.frame_for(&output);
            // From the frame rather than from the output, because that is the
            // scale its elements were laid out at.
            let magnify = scale / frame.scale.max(f64::MIN_POSITIVE);
            // Where this monitor's picture goes, and the rectangle it is held
            // to — its own, with the monitor at the origin, because the crop
            // happens before the move. See `render::desk_placement`.
            let (bounds, at) = crate::render::desk_placement(geometry, union, scale);
            elements.extend(
                crate::render::build_capture_with_budget(&frame, renderer, &mut effects)
                    .into_iter()
                    .filter_map(|element| {
                        let scaled = RescaleRenderElement::from_element(
                            element,
                            smithay::utils::Point::from((0, 0)),
                            magnify,
                        );
                        // Cropped away entirely: an element of this monitor's
                        // frame that belongs to another one, which is most of
                        // the shell every time.
                        let cropped = CropRenderElement::from_element(scaled, scale, bounds)?;
                        Some(RelocateRenderElement::from_element(
                            cropped,
                            at,
                            Relocate::Relative,
                        ))
                    }),
            );
        }

        // Front to back within an output, and in the space's order between
        // them. The order between them does not matter: two monitors do not
        // overlap, so nothing on one is ever in front of anything on another.
        Ok((elements, size))
    }

    /// Composite the whole desk straight into a consumer's buffer.
    pub(super) fn render_desk_into<R>(
        &mut self,
        target: smithay::backend::allocator::dmabuf::Dmabuf,
        renderer: &mut R,
    ) -> Result<(), CaptureError>
    where
        R: DmabufCaptureRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let (elements, size) = self.desk_elements(renderer)?;
        // Upright and unscaled: every element was already placed in the desk's
        // own physical pixels, including whatever rotation its monitor has.
        Self::render_elements_into_dmabuf(&elements, size, 1.0, target, renderer, "the desk")
    }

    /// Composite the whole desk and read it back, for a stream that cannot be
    /// drawn into directly.
    ///
    /// `sink` is handed the mapped pixels while the readback target is still
    /// alive, so a consumer that can take a slice — a client's shared memory
    /// or a PipeWire shared-memory buffer — writes from the mapping rather
    /// than from a copy of it.
    pub(super) fn read_desk_pixels<R, B, F>(
        &mut self,
        renderer: &mut R,
        sink: F,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        F: FnOnce(
            &[u8],
            smithay::utils::Size<i32, smithay::utils::Physical>,
        ) -> Result<(), CaptureError>,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let (elements, size) = self.desk_elements(renderer)?;
        let read_rect = smithay::utils::Rectangle::from_size((size.w, size.h).into());
        self.read_elements_pixels_with(
            &elements,
            ReadSpec {
                render_size: size,
                read_rect,
                scale: 1.0,
                what: "the desk",
            },
            renderer,
            sink,
        )
    }

    /// Composite `output` and write `region` of it into a client's shared
    /// memory buffer.
    ///
    /// Shared by both capture protocols. They disagree about how a client asks
    /// and how it is told, and not at all about what a screenshot is.
    pub fn copy_output_into<R, B>(
        &mut self,
        output: &Output,
        region: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
        overlay_cursor: bool,
        buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
        renderer: &mut R,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        // The region is revalidated against the current mode before any
        // compositing: a modeset or rotation since the copy queued can
        // leave it describing pixels that are no longer there.
        let mode_size = output
            .current_mode()
            .map(|mode| output.current_transform().transform_size(mode.size))
            .ok_or(CaptureError::Stopped("the output has no mode"))?;
        if !capture_region_servable(region, mode_size) {
            return Err(CaptureError::Stopped(
                "the copy's region no longer lies on the output",
            ));
        }
        // Straight from the readback mapping into the client's own memory.
        // Reading the pixels into a fresh `Vec` first and copying that into
        // the buffer afterwards was a second full-frame memcpy per copy.
        self.read_output_pixels_with::<R, B, _>(
            output,
            region,
            overlay_cursor,
            renderer,
            |pixels, size| {
                // Into the client's own memory. The shm path is the only one a
                // client can read without having allocated the buffer itself.
                blit_shm(buffer, pixels, size, "the copy")
            },
        )
    }

    /// Composite an output and read it back, packed, four bytes to a pixel.
    ///
    /// The shared half of every capture that cannot be drawn into directly: a
    /// client's shared memory, and a PipeWire buffer.
    ///
    /// `sink` is handed the mapped pixels while the readback target is still
    /// alive, so a caller that can consume a slice writes from the mapping
    /// rather than from a copy of it. The owned form is
    /// [`Self::read_output_pixels_owned`], for the portal-screenshot thread.
    pub fn read_output_pixels_with<R, B, F>(
        &mut self,
        output: &Output,
        region: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
        overlay_cursor: bool,
        renderer: &mut R,
        sink: F,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        F: FnOnce(
            &[u8],
            smithay::utils::Size<i32, smithay::utils::Physical>,
        ) -> Result<(), CaptureError>,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let source = self.mirror_source(output);
        let mut frame = self.frame_for(&source);
        if !overlay_cursor {
            // A screenshot with a pointer in it is rarely what was asked for,
            // and the client says which it wants.
            frame.cursor = crate::render::Cursor::Hidden;
        }

        let size = output
            .current_mode()
            .map(|mode| output.current_transform().transform_size(mode.size))
            .ok_or(CaptureError::Stopped("the output has no mode"))?;

        let elements = crate::render::build_capture(&frame, renderer);
        // What went into the copy. A capture that comes back black is either a
        // frame with nothing in it or a frame that was drawn and read back
        // wrong, and the picture alone cannot say which.
        tracing::debug!(
            "capture of {}: {} element(s), {} window(s), shell {}",
            output.name(),
            elements.len(),
            frame.windows.len(),
            if frame.shell.is_some() { "yes" } else { "no" }
        );

        let read_rect = smithay::utils::Rectangle::new(
            (region.loc.x, region.loc.y).into(),
            (region.size.w, region.size.h).into(),
        );
        self.read_elements_pixels_with(
            &elements,
            ReadSpec {
                render_size: size,
                read_rect,
                scale: output.current_scale().fractional_scale(),
                what: "the copy",
            },
            renderer,
            sink,
        )
    }

    /// [`Self::read_output_pixels_with`] with the pixels copied into an owned
    /// `Vec`.
    ///
    /// Kept for the portal-screenshot thread, which encodes the frame after
    /// this returns and so cannot borrow the mapping. A screenshot is not a
    /// frame: one copy here is what it has always paid, while the per-frame
    /// callers take the sink form and write the mapping straight into their
    /// destination.
    pub fn read_output_pixels_owned<R, B>(
        &mut self,
        output: &Output,
        region: smithay::utils::Rectangle<i32, smithay::utils::Physical>,
        overlay_cursor: bool,
        renderer: &mut R,
    ) -> Result<Vec<u8>, CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let mut pixels = Vec::new();
        self.read_output_pixels_with::<R, B, _>(
            output,
            region,
            overlay_cursor,
            renderer,
            |mapped, _size| {
                pixels = mapped.to_vec();
                Ok(())
            },
        )?;
        Ok(pixels)
    }

    /// Composite one window and copy it into a client's shared memory.
    ///
    /// The shm half of `render_window_into`, and the same relationship
    /// `copy_output_into` has to `render_output_into`: a client that could not
    /// allocate a DMA-BUF still gets its picture, at the cost of reading every
    /// pixel back.
    pub(super) fn copy_window_into<R, B>(
        &mut self,
        id: u32,
        buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
        renderer: &mut R,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        // Straight from the readback mapping into the client's own memory,
        // with no intermediate full-frame `Vec` in between.
        self.read_window_pixels::<R, B, _>(id, renderer, |pixels, size| {
            blit_shm(buffer, pixels, size, "the window")
        })
    }

    /// Composite one window straight into a buffer a consumer will read.
    ///
    /// The same picture `read_window_pixels` produces, drawn where it is going
    /// rather than read back and copied.
    pub(super) fn render_window_into<R>(
        &mut self,
        id: u32,
        target: smithay::backend::allocator::dmabuf::Dmabuf,
        renderer: &mut R,
    ) -> Result<(), CaptureError>
    where
        R: DmabufCaptureRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let (elements, size) = self.window_elements(id, renderer)?;
        Self::render_elements_into_dmabuf(&elements, size, 1.0, target, renderer, "a window")
    }

    /// One window's own surface tree, drawn at its own origin.
    ///
    /// Its own tree rather than the part of the screen it occupies: what is on
    /// top of a window belongs to the desktop, and a client that asked to share
    /// a window did not ask to share whatever is covering it. Drawn at the
    /// window's origin so the shadow a client draws outside its geometry falls
    /// off the edge rather than shifting the picture.
    ///
    /// Nothing at all while the session is locked, which every caller composites
    /// as a black frame of the right size. A screen is blanked for a lock by
    /// `frame_for` — see `Frame::locked_blank` — and a window is not drawn
    /// through that at all: it is its own surface tree, composited here, so a
    /// share of a window went on streaming what was in it across the lock
    /// screen. A share that stops rather than freezes: the last frame before
    /// the lock is as much of the desktop as the next one would be.
    fn window_elements<R>(
        &mut self,
        id: u32,
        renderer: &mut R,
    ) -> Result<WindowElements<R>, CaptureError>
    where
        R: CaptureRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let _ = self
            .window_capture_geometry(id)
            .ok_or(CaptureError::Stopped("window is not capturable"))?;
        let view = self
            .views
            .get(id)
            .ok_or(CaptureError::Stopped("no such window"))?;
        let window = view.window.clone();
        let capture_allowed = view.capture_allowed;
        self.window_elements_for(&window, capture_allowed, renderer)
    }

    fn window_elements_for<R>(
        &self,
        window: &smithay::desktop::Window,
        capture_allowed: bool,
        renderer: &mut R,
    ) -> Result<WindowElements<R>, CaptureError>
    where
        R: CaptureRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        use smithay::backend::renderer::element::Kind;
        use smithay::desktop::PopupManager;
        use smithay::wayland::seat::WaylandFocus as _;

        let geometry = window.geometry();
        if geometry.size.w <= 0 || geometry.size.h <= 0 {
            return Err(CaptureError::Stopped("that window has empty geometry"));
        }
        let size: smithay::utils::Size<i32, smithay::utils::Physical> =
            (geometry.size.w, geometry.size.h).into();
        let surface = window
            .wl_surface()
            .ok_or(CaptureError::Stopped("that window has no surface"))?
            .into_owned();
        if self.locked || !capture_allowed {
            return Ok((Vec::new(), size));
        }

        let root_at: smithay::utils::Point<i32, smithay::utils::Physical> =
            (-geometry.loc.x, -geometry.loc.y).into();
        let mut effects = crate::background_effect::BackgroundEffectBudget::default();
        let mut elements = Vec::new();
        for (popup, popup_offset) in PopupManager::popups_for_surface(&surface) {
            if !matches!(&popup, smithay::desktop::PopupKind::Xdg(_)) {
                continue;
            }
            let popup_at = root_at
                + (geometry.loc + popup_offset - popup.geometry().loc)
                    .to_f64()
                    .to_physical(1.0)
                    .to_i32_round();
            elements.extend(crate::render::render_surface_tree(
                renderer,
                popup.wl_surface(),
                popup_at,
                1.0,
                1.0,
                Kind::Unspecified,
                &mut effects,
            ));
        }
        elements.extend(crate::render::render_surface_tree(
            renderer,
            &surface,
            root_at,
            1.0,
            1.0,
            Kind::Unspecified,
            &mut effects,
        ));
        Ok((elements, size))
    }

    /// Composite one window on its own, and read it back.
    ///
    /// Its own surface tree rather than the part of the screen it occupies:
    /// what is on top of a window belongs to the desktop, and a client that
    /// asked to share a window did not ask to share whatever is covering it.
    ///
    /// `sink` is handed the mapped pixels while the readback target is still
    /// alive, so a caller that can consume a slice writes from the mapping
    /// rather than from a copy of it.
    pub(super) fn read_window_pixels<R, B, F>(
        &mut self,
        id: u32,
        renderer: &mut R,
        sink: F,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        F: FnOnce(
            &[u8],
            smithay::utils::Size<i32, smithay::utils::Physical>,
        ) -> Result<(), CaptureError>,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let (elements, size) = self.window_elements(id, renderer)?;
        self.read_window_elements_pixels(&elements, size, renderer, sink)
    }

    /// Composite a detached window handle (used for `windowsOut` ghosts after
    /// the view has already left `views` and `space`) and read it back.
    pub(super) fn read_window_pixels_for<R, B, F>(
        &mut self,
        window: &smithay::desktop::Window,
        capture_allowed: bool,
        renderer: &mut R,
        sink: F,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        F: FnOnce(
            &[u8],
            smithay::utils::Size<i32, smithay::utils::Physical>,
        ) -> Result<(), CaptureError>,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let (elements, size) = self.window_elements_for(window, capture_allowed, renderer)?;
        self.read_window_elements_pixels(&elements, size, renderer, sink)
    }

    fn read_window_elements_pixels<R, B, F>(
        &mut self,
        elements: &[crate::render::SurfaceElement<R>],
        size: smithay::utils::Size<i32, smithay::utils::Physical>,
        renderer: &mut R,
        sink: F,
    ) -> Result<(), CaptureError>
    where
        R: OffscreenCaptureRenderer<B>,
        B: 'static,
        F: FnOnce(
            &[u8],
            smithay::utils::Size<i32, smithay::utils::Physical>,
        ) -> Result<(), CaptureError>,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        let read_rect = smithay::utils::Rectangle::from_size((size.w, size.h).into());
        // A window, not an output: its own size, upright. A window is not
        // rotated by the screen it happens to be on — what a client asked
        // to capture is the window.
        self.read_elements_pixels_with(
            elements,
            ReadSpec {
                render_size: size,
                read_rect,
                scale: 1.0,
                what: "a window",
            },
            renderer,
            sink,
        )
    }
}

#[cfg(test)]
mod screenshot_writer_tests {
    use super::*;

    #[test]
    fn capture_error_maps_to_expected_failure_reasons() {
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;
        assert_eq!(
            CaptureError::BufferConstraints("bad stride".into()).failure_reason(),
            FailureReason::BufferConstraints
        );
        assert_eq!(
            CaptureError::Stopped("no such window").failure_reason(),
            FailureReason::Stopped
        );
        assert_eq!(
            CaptureError::Backend("bind failed".into()).failure_reason(),
            FailureReason::Unknown
        );
    }

    /// The budget is a budget: the slots go out at the cap and come back when
    /// the threads holding them end. Without the cap an application driving
    /// the Screenshot portal in a loop left one thread and one full frame per
    /// call on the heap; past it, a request is refused rather than queued.
    #[test]
    fn the_screenshot_encoder_budget_refuses_past_the_cap() {
        let slots: Vec<EncoderSlot> = (0..MAX_SCREENSHOT_ENCODERS)
            .map(|_| EncoderSlot::acquire().expect("the budget has room"))
            .collect();
        assert!(EncoderSlot::acquire().is_none());
        // A slot released by a thread that finished lets the next request in.
        drop(slots);
        assert!(EncoderSlot::acquire().is_some());
    }

    /// The reap grace starts at the publish, not at the reservation: a
    /// screenshot still being written is not a candidate however long its name
    /// has been held. Started at the reservation, the tick could take the name
    /// back under a slow writer, which then renamed its finished PNG into
    /// place with nothing tracking it — one leaked screenshot per slow take,
    /// for the rest of the session.
    #[test]
    fn a_screenshot_still_being_written_is_not_reaped() {
        // The tick confines itself to the real screenshot directory, so the
        // fixture lives there.
        let path = crate::screenshot::screenshot_temp_path().expect("a screenshot path");
        std::fs::write(&path, b"\x89PNG reserved").expect("reserved file");
        let mut temps = ScreenshotTemps::new();
        let claim = temps.reserve(path.clone());

        // A zero grace is long enough for anything already published, so an
        // entry that survives it is one the writer still holds.
        temps.reap(std::time::Duration::ZERO);
        assert_eq!(temps.entries.len(), 1, "a live reservation is kept");
        assert!(path.exists(), "the writer's file is left where it lies");

        // Once the writer is done with the name its window starts, and the
        // next tick with no grace to wait out takes it back.
        drop(claim);
        temps.reap(std::time::Duration::ZERO);
        assert!(temps.entries.is_empty(), "a published screenshot is reaped");
        assert!(!path.exists(), "the file goes with its entry");
    }
}

/// Which portal screenshot requests a render pass can still serve, and the two
/// places that give up on the rest.
///
/// A request is answered by a render pass for the output it named, and that
/// pass never runs for a head that has been unplugged or switched off — so a
/// request left in the queue is a portal call waiting on pixels that are never
/// coming. Dropping the request closes its reply channel, which the interface
/// reads as a failure. There are two ways out by design: the housekeeping
/// sweep (`reap_pending_screenshots`), and the same answer at the moment a
/// head goes away (`drop_pending_screenshots_for`), so a portal call does not
/// sit out the tick to learn that the screen it asked for is gone.
#[cfg(test)]
mod portal_screenshot_tests {
    use super::*;
    use smithay::output::{Mode, PhysicalProperties, Subpixel};
    use smithay::utils::Transform;

    /// The state these tests need: an event loop and a display, no compositor
    /// around them. No control socket, so the harness is constructible
    /// whatever `TMPDIR` the runner points at (see `harness_state` in
    /// `state/screencast.rs`).
    fn harness_state() -> ViewportState {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        ViewportState::new(&mut event_loop, display, None, false).expect("state")
    }

    /// A head as the backend hands one over: named, with a mode, not yet in
    /// the space. `output_powered` is true for a head no `udev` knows about,
    /// which is what makes these requests servable.
    fn head(name: &str) -> Output {
        let output = Output::new(
            name.to_owned(),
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
        output
    }

    /// A queued request and the channel the interface is waiting on, so a test
    /// can tell "still waiting" from "answered" (closed, or a reply).
    fn request(
        output: Option<&Output>,
    ) -> (
        crate::screenshot::PendingScreenshot,
        async_channel::Receiver<Result<String, String>>,
    ) {
        let (reply, answer) = async_channel::bounded(1);
        (
            crate::screenshot::PendingScreenshot {
                output: output.cloned(),
                window_id: None,
                reply,
                // Servability fixture: nothing here waits on the deadline.
                queued_at: std::time::Instant::now(),
            },
            answer,
        )
    }

    /// A request for a head that is mapped can still be served, so the sweep
    /// leaves it — and its portal call — alone.
    #[test]
    fn a_request_for_a_mapped_head_survives_the_sweep() {
        let mut state = harness_state();
        let output = head("UNIT-1");
        state.map_output_at(&output, (0, 0));

        let (queued, answer) = request(Some(&output));
        state.pending_screenshots.push(queued);
        state.reap_pending_screenshots();

        assert_eq!(
            state.pending_screenshots.len(),
            1,
            "a mapped, powered head is still drawn, so the request is answerable"
        );
        assert!(!answer.is_closed(), "its portal call is still waiting");
    }

    /// The sweep is the second line of defence: a request whose head has gone
    /// is dropped rather than left holding a portal call for the session.
    #[test]
    fn the_sweep_answers_a_request_whose_head_was_unplugged() {
        let mut state = harness_state();
        let output = head("UNIT-1");
        state.map_output_at(&output, (0, 0));
        let (queued, answer) = request(Some(&output));
        state.pending_screenshots.push(queued);

        // What `finish_unplugged` does with the head itself.
        state.space.unmap_output(&output);
        state.reap_pending_screenshots();

        assert!(
            state.pending_screenshots.is_empty(),
            "nothing will draw that head again"
        );
        assert!(
            matches!(answer.try_recv(), Err(async_channel::TryRecvError::Closed)),
            "the reply channel is closed, which the interface maps to a failed call"
        );
    }

    /// The drop path is the same answer without the wait: the request for the
    /// head that is going away is answered now, and a request for another head
    /// is untouched.
    #[test]
    fn dropping_for_a_head_answers_it_before_the_sweep() {
        let mut state = harness_state();
        let going = head("UNIT-1");
        let staying = head("UNIT-2");
        state.map_output_at(&going, (0, 0));
        state.map_output_at(&staying, (1920, 0));

        let (queued_going, answered) = request(Some(&going));
        let (queued_staying, untouched) = request(Some(&staying));
        state.pending_screenshots.push(queued_going);
        state.pending_screenshots.push(queued_staying);

        state.drop_pending_screenshots_for(&going);

        assert!(
            matches!(
                answered.try_recv(),
                Err(async_channel::TryRecvError::Closed)
            ),
            "the portal call for the unplugged head is answered at once, not on the next tick"
        );
        assert_eq!(
            state.pending_screenshots.len(),
            1,
            "the other head's request is not this head's to drop"
        );
        assert!(
            !untouched.is_closed(),
            "the request waiting on a live head keeps waiting"
        );
    }

    /// A request that named no head is served by the first one in the space,
    /// and by no other: it follows the first head, not a head of its own.
    ///
    /// This is the shape the power-off path has — the head is still in the
    /// space, only unlit — so the request that the first head's pass would
    /// have served has nobody to hand it to when that head stops being drawn.
    #[test]
    fn a_request_that_named_no_head_follows_the_first_one() {
        let mut state = harness_state();
        let first = head("UNIT-1");
        let second = head("UNIT-2");
        state.map_output_at(&first, (0, 0));
        state.map_output_at(&second, (1920, 0));
        assert_eq!(
            state.space.outputs().next().map(Output::name).as_deref(),
            Some("UNIT-1"),
            "these tests place the heads, so the first one is known"
        );

        let (queued, answer) = request(None);
        state.pending_screenshots.push(queued);

        state.reap_pending_screenshots();
        assert_eq!(
            state.pending_screenshots.len(),
            1,
            "the first head can serve it, so it is answerable"
        );

        state.drop_pending_screenshots_for(&second);
        assert_eq!(
            state.pending_screenshots.len(),
            1,
            "a request that named no head does not wait on the second one"
        );

        state.drop_pending_screenshots_for(&first);
        assert!(
            state.pending_screenshots.is_empty(),
            "it waits on the first head, so that head going away answers it"
        );
        assert!(answer.is_closed());
    }

    /// What every unplug call site actually does: the head is unmapped first
    /// and the drop runs afterwards. A request that named no head follows the
    /// head that is first *then* — so losing one head while another remains
    /// leaves it waiting on the surviving one, and only a space with no head
    /// left has nothing to serve it and is answered at once rather than on
    /// the tick.
    #[test]
    fn an_unnamed_request_survives_a_head_leaving_until_no_head_is_left() {
        let mut state = harness_state();
        let going = head("UNIT-1");
        let staying = head("UNIT-2");
        state.map_output_at(&going, (0, 0));
        state.map_output_at(&staying, (1920, 0));

        let (queued, answer) = request(None);
        state.pending_screenshots.push(queued);

        state.space.unmap_output(&going);
        state.drop_pending_screenshots_for(&going);
        assert_eq!(
            state.pending_screenshots.len(),
            1,
            "the next head is first now, and its pass is the one that serves it"
        );
        assert!(!answer.is_closed(), "so its portal call keeps waiting");
        assert_eq!(
            state.space.outputs().next().map(Output::name).as_deref(),
            Some("UNIT-2"),
            "the surviving head took the serving seat"
        );

        state.space.unmap_output(&staying);
        state.drop_pending_screenshots_for(&staying);
        assert!(
            state.pending_screenshots.is_empty(),
            "no head is left to draw it, so it is answered now, not by the tick"
        );
        assert!(answer.is_closed());
    }

    /// The pass that services a queued request rechecks the lock at the
    /// serving moment, not only at queue time: a request queued unlocked is
    /// answered with the named locked failure rather than read back into a
    /// black PNG + SUCCESS, and the servability sweep agrees it is gone
    /// the moment the session locks (`screenshot_request_servable`'s lock
    /// leg). The service call itself needs a renderer this harness has no
    /// way to drive, so what is pinned here is the shared predicate both
    /// halves ask — `service_portal_screenshots` recurses through it for
    /// the locked recheck, and the tick through it for the sweep.
    #[test]
    fn a_request_queued_before_the_lock_is_unservable_after_it() {
        let mut state = harness_state();
        let output = head("UNIT-1");
        state.map_output_at(&output, (0, 0));

        let (queued, answer) = request(Some(&output));
        state.pending_screenshots.push(queued);

        assert!(
            !state.locked
                && state
                    .pending_screenshots
                    .first()
                    .is_some_and(|request| state.screenshot_request_servable(request)),
            "unlocked and mapped, the request is answerable"
        );

        // The session locks between the ask and the pass that would serve
        // it — `lock_with_shell` / the external lock handler both land here.
        state.locked = true;

        assert!(
            !state
                .pending_screenshots
                .first()
                .is_some_and(|request| state.screenshot_request_servable(request)),
            "the lock makes a queued-unlocked request unservable, never a black success"
        );
        state.reap_pending_screenshots();
        assert!(
            state.pending_screenshots.is_empty(),
            "the sweep drops it rather than leaving it to be read back black"
        );
        assert!(
            matches!(answer.try_recv(), Err(async_channel::TryRecvError::Closed)),
            "dropping closes the channel, which the interface maps to a failed call"
        );
    }

    /// The portal path here has no window arm, so a request that named a
    /// window can never be served and the sweep must not leave it queued.
    #[test]
    fn a_request_for_a_window_is_never_servable() {
        let mut state = harness_state();
        let output = head("UNIT-1");
        state.map_output_at(&output, (0, 0));

        let (reply, answer) = async_channel::bounded(1);
        state
            .pending_screenshots
            .push(crate::screenshot::PendingScreenshot {
                output: Some(output.clone()),
                window_id: Some(7),
                reply,
                // Fresh: the window arm is what this test rules out, so the
                // deadline must not be the reason the sweep drops it.
                queued_at: std::time::Instant::now(),
            });

        state.reap_pending_screenshots();

        assert!(state.pending_screenshots.is_empty());
        assert!(
            answer.is_closed(),
            "the interface never queues a window request, and this path cannot answer one"
        );
    }

    /// The item of `source` whose signature contains `marker`, up to the next
    /// item at the same level. A source guard rather than a behavioural one:
    /// the unplug sites are backend-shaped (a DRM device mid-scan, a GPU that
    /// has just gone) and cannot be driven from a unit test, so what is pinned
    /// is that each one drops the waiting requests where it takes the head out
    /// of the space.
    fn function_body<'a>(source: &'a str, marker: &str) -> &'a str {
        let start = source
            .find(marker)
            .unwrap_or_else(|| panic!("{marker} is gone from the source"));
        let rest = &source[start..];
        let end = [
            "\n    fn ",
            "\n    pub fn ",
            "\nfn ",
            "\npub fn ",
            "\nimpl ",
            "\nmod ",
        ]
        .iter()
        .filter_map(|next| rest.find(next))
        .min()
        .unwrap_or(rest.len());
        &rest[..end]
    }

    /// Every way a head leaves the desktop — a monitor unplugged, a GPU gone,
    /// a virtual output removed — answers the portal calls waiting on it. The
    /// housekeeping tick covers each of them a second later; a portal call
    /// that hangs for a second on a screen that is already gone is what this
    /// closes, and a path that forgets it is a call that waits out the tick.
    #[test]
    fn every_unplug_site_drops_the_heads_waiting_requests() {
        for (source, marker) in [
            (include_str!("../udev.rs"), "fn finish_unplugged"),
            (include_str!("../recovery.rs"), "fn drop_device_outputs"),
            (include_str!("../headless.rs"), "pub fn remove"),
        ] {
            let source = source.split("#[cfg(test)]").next().unwrap_or(source);
            let body = function_body(source, marker);
            let unmapped = body.find("space.unmap_output").unwrap_or_else(|| {
                panic!("{marker} no longer unmaps its head; this guard needs moving")
            });
            let dropped = body
                .find("drop_pending_screenshots_for")
                .unwrap_or_else(|| {
                    panic!(
                        "{marker} takes the head out of the space without answering the \
                     portal calls waiting on it: they wait out the housekeeping tick"
                    )
                });
            assert!(
                dropped > unmapped,
                "{marker} must drop the requests after the head leaves the space: a \
                 request that named no head has to see the head that is left"
            );
        }
    }
}

/// Behavioural tests for the screencopy and image-copy queues: reaping,
/// expiry, servability, the fence gate, and the mode-change revalidation
/// the serve paths apply before compositing. The portal-screenshot
/// equivalents above pin the harness shape; these pin the other two
/// queues the same way, so the teardown and staleness seams cannot
/// regress in silence.
///
/// What cannot be driven here: a queued `PendingCopy` needs a live
/// `ZwlrScreencopyFrameV1` protocol object, and a queued image-copy
/// `Frame` needs a live session — neither exists without a client on a
/// socketpair, and building one around `ViewportState` is exactly what
/// the screencopy wire tests in `screencopy.rs` and the image-copy wire
/// tests in `handlers/capture.rs` do. So the queue mechanics that need
/// no protocol object (expiry deadlines, region and size revalidation,
/// the fence gate's empty-queue answer, the immediate-drop sites) are
/// pinned here, and the wire paths pin the rest.
#[cfg(test)]
mod capture_queue_tests {
    use super::*;
    use smithay::output::{Mode, PhysicalProperties, Subpixel};
    use smithay::utils::Transform;

    fn harness_state() -> ViewportState {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        ViewportState::new(&mut event_loop, display, None, false).expect("state")
    }

    fn head(name: &str) -> Output {
        let output = Output::new(
            name.to_owned(),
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
        output
    }

    fn set_mode(output: &Output, size: (i32, i32), transform: Transform) {
        let mode = Mode {
            size: size.into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), Some(transform), None, None);
    }

    fn size(w: i32, h: i32) -> smithay::utils::Size<i32, smithay::utils::Physical> {
        (w, h).into()
    }

    fn rect(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
        smithay::utils::Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A region frozen against one mode is served only while it still
    /// lies on the output: a modeset to a smaller mode, or a rotation
    /// that swaps the axes, strands it — and serving it would copy a
    /// wrong sub-rectangle (or fail only after a full composite).
    #[test]
    fn a_frozen_region_is_servable_only_on_the_mode_it_was_taken_against() {
        let mode = size(1920, 1080);
        assert!(
            capture_region_servable(rect(0, 0, 1920, 1080), mode),
            "the whole output"
        );
        assert!(
            capture_region_servable(rect(100, 100, 800, 600), mode),
            "inside it"
        );
        assert!(
            capture_region_servable(rect(1120, 480, 800, 600), mode),
            "exactly to the far edge"
        );
        assert!(
            !capture_region_servable(rect(0, 0, 1920, 1080), size(1280, 720)),
            "a smaller mode after a modeset"
        );
        assert!(
            !capture_region_servable(rect(0, 0, 1920, 1080), size(1080, 1920)),
            "the same panel rotated"
        );
        assert!(
            !capture_region_servable(rect(1200, 0, 800, 600), mode),
            "past the far edge"
        );
        assert!(
            !capture_region_servable(rect(-1, 0, 100, 100), mode),
            "a negative origin"
        );
        assert!(
            !capture_region_servable(rect(0, 0, 0, 100), mode),
            "an empty region"
        );
        // Wire extremes must not wrap into a passing answer.
        assert!(!capture_region_servable(
            rect(i32::MAX, 0, i32::MAX, 10),
            mode
        ));
    }

    /// The negotiated size is revalidated the same way: a modeset or
    /// rotation between queueing and serving changes the source size,
    /// and the client's buffer was sized for the old one.
    #[test]
    fn a_negotiated_size_matches_only_the_mode_it_was_taken_against() {
        assert!(
            capture_expected_size_matches(None, None),
            "nothing recorded, nothing gated"
        );
        assert!(capture_expected_size_matches(None, Some(size(1920, 1080))));
        assert!(
            !capture_expected_size_matches(Some(size(1920, 1080)), None),
            "a known expectation against a sizeless source has nothing to serve"
        );
        assert!(capture_expected_size_matches(
            Some(size(1920, 1080)),
            Some(size(1920, 1080))
        ));
        assert!(
            !capture_expected_size_matches(Some(size(1920, 1080)), Some(size(1280, 720))),
            "a modeset since queueing"
        );
        assert!(
            !capture_expected_size_matches(Some(size(1920, 1080)), Some(size(1080, 1920))),
            "a rotation since queueing"
        );
    }

    /// `capture_expected_size` reads the live mode (transform applied)
    /// for an output and the live space geometry for a window; a source
    /// with no current size records nothing.
    #[test]
    fn the_recorded_size_follows_the_live_mode_and_window() {
        let mut state = harness_state();
        let output = head("UNIT-1");
        state.map_output_at(&output, (0, 0));

        let target = CaptureTarget::Output(output.clone());
        assert_eq!(
            capture_expected_size(&state, &target),
            Some(size(1920, 1080)),
            "the transformed current mode"
        );

        set_mode(&output, (1920, 1080), Transform::_90);
        assert_eq!(
            capture_expected_size(&state, &target),
            Some(size(1080, 1920)),
            "a rotation swaps the negotiated size"
        );

        // A window id with no view records nothing.
        let gone = CaptureTarget::Window(9999);
        assert_eq!(capture_expected_size(&state, &gone), None);
    }

    /// The image-copy servability seam: an output target is servable
    /// while the head is in the space (and powered — a head no `udev`
    /// knows about reads as powered, which is the harness case); once
    /// the head leaves the space no pass can serve it.
    #[test]
    fn an_output_target_is_servable_while_its_head_is_in_the_space() {
        let mut state = harness_state();
        let output = head("UNIT-1");
        let target = CaptureTarget::Output(output.clone());

        assert!(
            !state.capture_target_servable(&target),
            "not yet in the space: no pass will draw it"
        );

        state.map_output_at(&output, (0, 0));
        assert!(
            state.capture_target_servable(&target),
            "mapped and powered: a pass will draw it"
        );

        state.space.unmap_output(&output);
        assert!(
            !state.capture_target_servable(&target),
            "unplugged: the frame has nowhere left to run"
        );
    }

    /// A window target with no view is never servable — the window
    /// closed, or never existed.
    #[test]
    fn a_window_target_without_a_view_is_never_servable() {
        let state = harness_state();
        assert!(!state.capture_target_servable(&CaptureTarget::Window(9999)));
    }

    /// The fence gate with nothing waiting on pixels is open without
    /// touching the carried-points map — the ordinary, hot case.
    #[test]
    fn the_fence_gate_is_open_when_nothing_is_waiting() {
        let mut state = harness_state();
        assert!(!state.capture_wants_fences_blocked());
        assert!(
            state.capture_service_ready(),
            "nothing queued: capture runs"
        );
        assert!(!state.capture_retry_armed, "and no retry is armed");
    }

    /// The expiry arithmetic the gate and both reaps share: fresh is
    /// fresh, the deadline itself is expired, and the account of an
    /// expired screencopy follows the portal sweep's (deadline first,
    /// so an expired request is never also counted unservable).
    #[test]
    fn queue_expiry_lapses_exactly_at_the_deadline() {
        let queued_at = std::time::Instant::now();
        let fresh = queued_at + CAPTURE_QUEUE_TIMEOUT - std::time::Duration::from_millis(1);
        let lapsed = queued_at + CAPTURE_QUEUE_TIMEOUT;
        assert!(fresh.saturating_duration_since(queued_at) < CAPTURE_QUEUE_TIMEOUT);
        assert!(lapsed.saturating_duration_since(queued_at) >= CAPTURE_QUEUE_TIMEOUT);
        assert_eq!(
            CAPTURE_QUEUE_TIMEOUT,
            crate::screenshot::SCREENSHOT_TIMEOUT,
            "both capture queues wait the same ten seconds the portal does"
        );
    }

    /// The empty queues reap to nothing, on every tick, without
    /// touching the space — the ordinary case the housekeeping tick
    /// pays for it on.
    #[test]
    fn empty_queues_reap_to_nothing() {
        let mut state = harness_state();
        state.reap_pending_copies();
        state.reap_pending_capture_frames();
        assert!(state.pending_copies.is_empty());
        assert!(state.pending_capture_frames.is_empty());
    }

    /// The item of `source` whose signature contains `marker`, up to the
    /// next item at the same level. A source guard rather than a
    /// behavioural one: the unplug sites are backend-shaped (a DRM scan,
    /// a GPU that has just gone, a head being disabled) and cannot be
    /// driven from a unit test, so what is pinned is that each one drops
    /// *all three* capture queues where it takes the head out of the
    /// space — the power-off path's answer, at the moment the head
    /// leaves, rather than a second later on the housekeeping tick.
    /// Mirrors `portal_screenshot_tests::function_body`.
    fn function_body<'a>(source: &'a str, marker: &str) -> &'a str {
        let start = source
            .find(marker)
            .unwrap_or_else(|| panic!("{marker} is gone from the source"));
        let rest = &source[start..];
        let end = [
            "\n    fn ",
            "\n    pub fn ",
            "\nfn ",
            "\npub fn ",
            "\nimpl ",
            "\nmod ",
        ]
        .iter()
        .filter_map(|next| rest.find(next))
        .min()
        .unwrap_or(rest.len());
        &rest[..end]
    }

    fn assert_drops_all_three(source: &str, marker: &str) {
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let body = function_body(source, marker);
        let unmapped = body.find("space.unmap_output").unwrap_or_else(|| {
            panic!("{marker} no longer unmaps its head; this guard needs moving")
        });
        for dropper in [
            "drop_pending_screenshots_for",
            "drop_pending_copies_for",
            "drop_pending_capture_frames_for",
        ] {
            let dropped = body.find(dropper).unwrap_or_else(|| {
                panic!(
                    "{marker} takes the head out of the space without dropping                      {dropper}: those clients wait out the housekeeping tick"
                )
            });
            assert!(
                dropped > unmapped,
                "{marker} must drop {dropper} after the head leaves the space"
            );
        }
    }

    /// Every way a head leaves the desktop — unplug, GPU loss, virtual
    /// removal — answers all three capture queues at once, matching
    /// the power-off path.
    #[test]
    fn every_unplug_site_drops_all_three_capture_queues() {
        assert_drops_all_three(include_str!("../udev.rs"), "fn finish_unplugged");
        assert_drops_all_three(include_str!("../recovery.rs"), "fn drop_device_outputs");
        assert_drops_all_three(include_str!("../headless.rs"), "pub fn remove");
    }

    /// Disabling a head and mirroring a sink take the head out of the
    /// space the same way; both already dropped screencopies and portal
    /// screenshots and now drop image-capture frames too.
    #[test]
    fn disable_and_mirror_drop_their_capture_frames() {
        let outputs = include_str!("outputs.rs");
        let outputs = outputs.split("#[cfg(test)]").next().unwrap_or(outputs);
        for marker in ["fn set_output_enabled", "fn configure_mirror"] {
            let body = function_body(outputs, marker);
            assert!(
                body.contains("drop_pending_capture_frames_for"),
                "{marker} must drop image-capture frames when the head leaves the space"
            );
            assert!(
                body.contains("drop_pending_copies_for"),
                "{marker} must drop screencopies when the head leaves the space"
            );
        }
    }

    /// One composite per service pass: the screencopy serve groups by
    /// `overlay_cursor` and builds the output's elements once per
    /// group, instead of recompositing per copy. Pinned at the source
    /// because driving `service_screencopy` needs a renderer.
    #[test]
    fn service_screencopy_composites_once_per_pass() {
        let source = include_str!("capture.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let body = function_body(source, "fn service_screencopy");
        assert!(
            body.contains("build_capture"),
            "the serve builds capture elements"
        );
        assert!(
            body.contains("overlay_cursor"),
            "grouped by overlay_cursor, so the pointer variant is never shared"
        );
        assert!(
            !body.contains("copy_one"),
            "no per-copy composite remains in the serve path"
        );
        assert!(
            body.matches("self.frame_for").count() == 1,
            "frame_for runs once per pass (per cursor group), not once per copy"
        );
    }

    /// Both serve paths revalidate against the current mode before
    /// compositing: the screencopy region and the image-copy negotiated
    /// size. Pinned at the source for the same renderer reason.
    #[test]
    fn both_serve_paths_revalidate_against_the_current_mode() {
        let source = include_str!("capture.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        let screencopy = function_body(source, "fn service_screencopy");
        assert!(
            screencopy.contains("capture_region_servable"),
            "screencopy revalidates its frozen region before compositing"
        );

        let image = function_body(source, "fn service_image_capture");
        assert!(
            image.contains("capture_expected_size_matches"),
            "image-copy revalidates its negotiated size before compositing"
        );

        let copy_out = function_body(source, "fn copy_output_into");
        assert!(
            copy_out.contains("capture_region_servable"),
            "copy_output_into revalidates its region before compositing"
        );
    }

    /// Both paths that composite an output render the frame at
    /// `transform_size(mode.size)` with `Transform::Normal`, so the client's
    /// buffer holds the picture the monitor shows, already upright — the
    /// rotation is in the size the frame was negotiated at, not left for the
    /// consumer. The success event therefore has to say `Normal`: reporting
    /// the output's transform has a recorder turn a picture that was never
    /// turned, which is a sideways or upside-down recording of a rotated or
    /// flipped monitor. Pinned at the source because driving
    /// `service_image_capture` needs a renderer and a live capture session.
    #[test]
    fn an_image_capture_reports_the_transform_its_buffer_is_in() {
        let source = include_str!("capture.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        // The two composite paths draw upright, into a framebuffer the caller
        // sized for the output's transform (the helper takes that size as an
        // argument — the rotation is in the size, not in the draw).
        for marker in [
            "fn render_elements_into_dmabuf",
            "fn read_elements_pixels_with",
        ] {
            let body = function_body(source, marker);
            assert!(
                body.contains("Transform::Normal"),
                "{marker} composites upright: the buffer is in the shown orientation"
            );
        }
        for marker in ["fn render_output_into", "fn read_output_pixels_with"] {
            let body = function_body(source, marker);
            assert!(
                body.contains("transform_size"),
                "{marker} sizes its buffer for the output's transform, so its content is \
                 already the displayed picture"
            );
        }

        let image = function_body(source, "fn service_image_capture");
        assert!(
            image.contains("frame.success(smithay::utils::Transform::Normal"),
            "an output frame is upright, so Normal is the transform that describes it"
        );
        assert!(
            !image.contains("frame.success(frame_output.current_transform()"),
            "the output's transform would double-transform an upright buffer"
        );
    }

    /// The drop sites run after the head has left the space
    /// (`every_unplug_site_drops_all_three_capture_queues`), so
    /// `space.output_geometry` of that head is already `None` and
    /// `window_is_on` answers false for every window on it. A window frame
    /// therefore cannot be decided by the space any more — it is answered
    /// here only when no head is left to draw it, and the shell's re-layout
    /// onto a surviving head plus the tick handle the rest. Pinned at the
    /// source: a queued frame needs a live capture session, which a unit test
    /// cannot build.
    #[test]
    fn the_frame_drop_answers_a_window_only_when_no_head_is_left() {
        let source = include_str!("capture.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let body = function_body(source, "fn drop_pending_capture_frames_for");
        assert!(
            body.contains("let no_head_left = self.space.outputs().next().is_none()"),
            "the drop has to ask the space as it stands, not as it was before the unmap"
        );
        assert!(
            body.contains("no_head_left || self.window_is_on(*id, output)"),
            "a window frame is answered with no head left, and otherwise left to the \
             surviving head's pass — `window_is_on` alone is false for the head that left"
        );
    }

    /// A pass that runs out of encoder slots, or whose share of the queue is
    /// full, leaves requests this same screen is owed. The writer thread that
    /// holds a slot cannot wake the event loop when it finishes, and a desk at
    /// rest draws nothing more — so without a retry the leftovers sit through
    /// `SCREENSHOT_TIMEOUT` and are answered failed for want of a frame a
    /// later pass had room for. Pinned at the source, because driving the pass
    /// needs a renderer and a live screenshot queue.
    #[test]
    fn a_pass_that_leaves_screenshots_queued_asks_for_the_next_one() {
        let source = include_str!("capture.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let body = function_body(source, "fn service_portal_screenshots");
        assert!(
            body.contains("if room == 0 {")
                && body[body.find("if room == 0 {").expect("the budget arm")..]
                    .contains("arm_screenshot_retry()"),
            "an exhausted encoder budget has to ask for the pass that will have a slot"
        );
        assert!(
            body.contains("let mut ours_left = 0usize;")
                && body.contains("if ours_left > 0 {")
                && body.contains("self.arm_screenshot_retry();"),
            "and so does a share of the queue that filled before this screen's requests \
             were all taken"
        );
        assert!(
            body.contains("self.screenshot_waits_on_pass(&request, output)"),
            "the drain and the retry have to agree on whose request is waiting, or an \
             output arms a retry for a request another screen's pass owns"
        );
    }
}
