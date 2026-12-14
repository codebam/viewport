// SPDX-License-Identifier: GPL-3.0-or-later
//
// wlr-screencopy-v1: screenshots and screen recording.
//
// Smithay implements this one nowhere, so the dispatch is here. The bindings
// come from wayland-protocols-wlr, which Smithay re-exports, so what is
// written by hand is the protocol's behaviour rather than its wire format.
//
// The copy itself is the renderer's `ExportMem`, which already exists — it is
// what the diagnostic capture in `dump.rs` uses. A frame is composited into an
// offscreen and read back into the client's shared memory, which is the only
// way to hand a client pixels it can use: a client asking for a screenshot
// cannot be given a DMA-BUF it has no way to map.
//
// Sandboxed clients do not see this global. They must use the portal, where a
// source is selected through compositor-owned consent UI.

use std::sync::Mutex;

use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Physical, Rectangle, Size};

/// The version of wlr-screencopy-v1 this implements.
///
/// Version 3 is where `buffer_done` arrived, and a client that binds this
/// global is sent it once the buffer events that ask for a copy are complete.
/// The pinned `wayland-protocols-wlr` XML declares the same version, and
/// `handlers::tests` pins the two together.
pub(crate) const VERSION: u32 = 3;

/// What a client asked for.
#[derive(Debug)]
pub struct FrameState {
    pub output: Output,
    /// The region of the output, in its own pixels.
    pub region: Rectangle<i32, Physical>,
    /// Whether to draw the pointer into the copy.
    pub overlay_cursor: bool,
    /// Set once the client has attached a buffer and asked for the copy, so a
    /// second request on the same frame can be refused rather than served.
    pub copied: Mutex<bool>,
}

/// The global.
#[derive(Debug, Default)]
pub struct ScreencopyState;

impl ScreencopyState {
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrScreencopyManagerV1, ()> + 'static,
    {
        display.create_global::<D, ZwlrScreencopyManagerV1, _>(VERSION, ());
        Self
    }
}

/// What the compositor has to be able to do for a copy to happen.
pub trait ScreencopyHandler {
    /// Remember that this frame wants a copy of `state.output`.
    ///
    /// The copy itself happens the next time that output is drawn, because
    /// that is where the renderer is: the nested backend's lives inside its
    /// event loop and the compositor cannot reach it from here. Compositing
    /// on the next frame is also what the protocol describes — a client asks
    /// for a frame and is told when one is ready.
    fn queue_copy(
        &mut self,
        frame: &ZwlrScreencopyFrameV1,
        state: &FrameState,
        buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
        with_damage: bool,
    ) -> Result<(), String>;
}

impl<D> GlobalDispatch<ZwlrScreencopyManagerV1, (), D> for ScreencopyState
where
    D: GlobalDispatch<ZwlrScreencopyManagerV1, ()>
        + Dispatch<ZwlrScreencopyManagerV1, ()>
        + Dispatch<ZwlrScreencopyFrameV1, FrameState>
        + ScreencopyHandler
        + 'static,
{
    fn bind(
        _state: &mut D,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _global_data: &()) -> bool {
        client
            .get_data::<crate::state::ClientState>()
            .is_none_or(|data| data.security_context.is_none())
    }
}

impl<D> Dispatch<ZwlrScreencopyManagerV1, (), D> for ScreencopyState
where
    D: Dispatch<ZwlrScreencopyManagerV1, ()>
        + Dispatch<ZwlrScreencopyFrameV1, FrameState>
        + ScreencopyHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _manager: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        let (frame, output, region, overlay_cursor) = match request {
            zwlr_screencopy_manager_v1::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                let Some(output) = Output::from_resource(&output) else {
                    // An output that has gone since the client looked it up.
                    // Initialising and failing is the only way to tell it:
                    // there is no error on the manager for this. The output is
                    // a placeholder for the same reason gamma's is — the frame
                    // needs one to exist, and nothing will ever be copied into
                    // it, because `copied` starts set and a second request on
                    // the frame is refused.
                    let frame = data_init.init(
                        frame,
                        FrameState {
                            output: gone_output(),
                            region: Rectangle::default(),
                            overlay_cursor: false,
                            copied: Mutex::new(true),
                        },
                    );
                    frame.failed();
                    return;
                };
                let size = output
                    .current_mode()
                    .map(|mode| output.current_transform().transform_size(mode.size))
                    .unwrap_or_default();
                (
                    frame,
                    output,
                    Rectangle::from_size((size.w, size.h).into()),
                    overlay_cursor != 0,
                )
            }
            zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                let Some(output) = Output::from_resource(&output) else {
                    // An output that has gone since the client looked it up.
                    // This arm carries a `new_id` frame, so returning without
                    // initialising it is not "do nothing" — wayland-backend
                    // treats a created object with no data as a fatal error.
                    // The frame is initialised and failed, exactly as the
                    // `CaptureOutput` arm above does.
                    let frame = data_init.init(
                        frame,
                        FrameState {
                            output: gone_output(),
                            region: Rectangle::default(),
                            overlay_cursor: overlay_cursor != 0,
                            copied: Mutex::new(true),
                        },
                    );
                    frame.failed();
                    return;
                };
                // The same transformed size `CaptureOutput` uses: the client
                // speaks in output pixels, which after a rotation are not the
                // mode's.
                let size = output
                    .current_mode()
                    .map(|mode| output.current_transform().transform_size(mode.size))
                    .unwrap_or_default();
                let region = clamp_region(x, y, width, height, size);
                if region.size.w == 0 || region.size.h == 0 {
                    // Nothing of the request lies on the output — negatives,
                    // an origin past the far edge, or a zero size. The frame
                    // is initialised and failed rather than dropped, the same
                    // discipline as a capture of an output that has gone: the
                    // object exists so the failure can be named on it, and
                    // `copied` starts set so nothing can be served from it.
                    let frame = data_init.init(
                        frame,
                        FrameState {
                            output,
                            region,
                            overlay_cursor: overlay_cursor != 0,
                            copied: Mutex::new(true),
                        },
                    );
                    frame.failed();
                    return;
                }
                (frame, output, region, overlay_cursor != 0)
            }
            zwlr_screencopy_manager_v1::Request::Destroy => return,
            _ => return,
        };

        let _ = state;
        let size = region.size;
        let Some((width, height, stride)) = shm_buffer_layout(size) else {
            // A dimension the protocol's `u32` fields cannot describe, or a
            // frame too large to serve from shared memory. `failed` is this
            // file's answer for a frame it cannot copy, and the object exists
            // so the client is told rather than left waiting.
            tracing::warn!(
                "screencopy: refusing an unservable {}x{} frame",
                size.w,
                size.h
            );
            let frame = data_init.init(
                frame,
                FrameState {
                    output,
                    region,
                    overlay_cursor,
                    copied: Mutex::new(true),
                },
            );
            frame.failed();
            return;
        };
        let frame = data_init.init(
            frame,
            FrameState {
                output,
                region,
                overlay_cursor,
                copied: Mutex::new(false),
            },
        );

        // Only shared memory. A client asking for a screenshot has to be able
        // to read the pixels, and it cannot map a DMA-BUF it did not allocate.
        //
        // XRGB rather than ARGB: a screenshot has no transparency to carry,
        // and a client that treats the fourth byte as alpha would show the
        // whole image as see-through.
        frame.buffer(wl_shm::Format::Xrgb8888, width, height, stride);
        // buffer_done arrived in version 3. Sending it to a client that bound
        // an earlier one is a protocol error on an object that has no such
        // event, and the client drops the connection rather than the message.
        if frame.version() >= 3 {
            frame.buffer_done();
        }
    }
}

impl<D> Dispatch<ZwlrScreencopyFrameV1, FrameState, D> for ScreencopyState
where
    D: Dispatch<ZwlrScreencopyFrameV1, FrameState> + ScreencopyHandler + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        data: &FrameState,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let (buffer, with_damage) = match request {
            zwlr_screencopy_frame_v1::Request::Copy { buffer } => (buffer, false),
            zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => (buffer, true),
            zwlr_screencopy_frame_v1::Request::Destroy => return,
            _ => return,
        };

        // One copy per frame object. A second is a protocol error rather than
        // a second screenshot.
        {
            let mut copied = crate::dbus_util::lock_unpoisoned(&data.copied);
            if *copied {
                frame.post_error(
                    zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                    "this frame has already been copied",
                );
                return;
            }
            *copied = true;
        }

        // Refuse a buffer that cannot hold the copy before queueing it. The
        // blit in `state.rs` rechecks this at serve time and fails the frame
        // there too, but only after the output has been composited offscreen —
        // and a handler that never validates (the test handler is not the only
        // kind there is) would queue the doomed copy and claim `ready` over
        // pixels that were never written. The frame's region is the size the
        // client was offered in its `buffer` event, so anything smaller — or
        // not shared memory at all, which this protocol never serves — is a
        // failed frame now, not a queued one. Checked on the buffer's own
        // geometry: width, height, offset, stride and the far edge of the
        // mapping (see `buffer_fits_region`), so the refusal happens here
        // rather than after a full composite.
        if let Err(e) = buffer_fits_region(&buffer, data.region.size) {
            tracing::warn!("screencopy failed: {e}");
            frame.failed();
            return;
        }

        if let Err(e) = state.queue_copy(frame, data, &buffer, with_damage) {
            tracing::warn!("screencopy failed: {e}");
            frame.failed();
        }
        // Nothing else is sent here. `flags`, `damage` and `ready` belong to
        // the copy, and the copy has not happened yet — a `ready` now would
        // tell the client its screenshot was in a buffer that still holds
        // whatever it held before.
    }
}

/// Whether `buffer` can hold a copy of `region`.
///
/// The size the client was offered in the frame's `buffer` event is the
/// region's, so a buffer whose own width/height fall short of it — or one
/// that is not shared memory at all, which this protocol never serves —
/// cannot be written to. Refusing it here, before the copy is queued, is
/// what keeps an undersized buffer a failed frame rather than a queued copy
/// that a handler which never validates would serve as `ready` over
/// unwritten pixels. The mapping's length is not the geometry: a pool can
/// back a buffer smaller than the frame while the pool itself is large, so
/// the width and height the client declared are what is checked.
///
/// The whole geometry, not just the size: `offset` and `stride` are the
/// client's own `create_buffer` arguments and are signed on the wire, so a
/// buffer at the right size but with a tight stride or a far offset is
/// checked here too — the same far-edge computation the serve-time blit
/// makes (`shm_blit_dest` in `state.rs`, sharing `shm_buffer_geometry`).
/// Smithay's `create_buffer` validation refuses most of those shapes
/// first (a protocol error rather than a buffer this check sees), and a
/// pool can only grow, so in practice this far-edge half is defence in
/// depth: it pins the queue-time contract to the same computation the
/// blit trusts for the writes, so a future change to either validation
/// cannot quietly reopen the gap. The live case it catches unchanged is
/// the image-copy one — a buffer sized to stale session constraints —
/// which `handlers/capture.rs` checks the same way.
fn buffer_fits_region(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    region: Size<i32, Physical>,
) -> Result<(), String> {
    smithay::wayland::shm::with_buffer_contents(buffer, |_ptr, len, data| {
        if data.width < region.w || data.height < region.h {
            return Err(format!(
                "the client's buffer is {}x{} and the copy is {}x{}",
                data.width, data.height, region.w, region.h
            ));
        }
        if crate::state::shm_buffer_geometry(data.offset, data.stride, len, region.w as usize * 4, region.h as usize).is_err() {
            return Err(format!(
                "the client's buffer geometry (offset {}, stride {}, {}-byte mapping) cannot hold a {}x{} copy",
                data.offset, data.stride, len, region.w, region.h
            ));
        }
        Ok(())
    })
    .map_err(|e| format!("the client did not give shared memory: {e}"))?
}

/// Finish a frame whose copy succeeded.
///
/// `with_damage` is whether the client used `copy_with_damage`; a client that
/// used plain `copy` is not expecting a damage event and wlroots does not send
/// one.
pub fn finish(frame: &ZwlrScreencopyFrameV1, region: Rectangle<i32, Physical>, with_damage: bool) {
    // No y_invert: what is read back is already the way round the client
    // expects, and claiming otherwise would have it flip a correct image.
    frame.flags(zwlr_screencopy_frame_v1::Flags::empty());

    // The whole region, because this compositor composites the copy fresh
    // rather than tracking what changed since a previous one — claiming
    // narrower damage would be a lie a recorder acts on. Damage arrived in
    // version 2.
    if with_damage && frame.version() >= 2 {
        if let (Ok(width), Ok(height)) =
            (u32::try_from(region.size.w), u32::try_from(region.size.h))
        {
            frame.damage(0, 0, width, height);
        }
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    frame.ready(
        (secs >> 32) as u32,
        (secs & 0xffff_ffff) as u32,
        now.subsec_nanos(),
    );
}

/// An output that stands in for one that has gone.
///
/// A `FrameState` needs an output whether or not anything will be copied into
/// it. Frames carrying this one are failed before they leave the request arm,
/// so none of its fields are ever read.
fn gone_output() -> Output {
    Output::new(
        "gone".to_owned(),
        smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        },
    )
}

/// The part of the requested rectangle that lies on an output of `size`.
///
/// The client's numbers are unvalidated wire values: negatives, an origin
/// past the far edge, and `i32::MAX` extents are all legal to send. This is
/// their intersection with the output, computed wide rather than through
/// `Rectangle::intersection`, which adds size to location in `i32` and so
/// overflows on exactly the extreme values a client is free to send. An
/// empty result means nothing of the request is on the output, and the frame
/// fails rather than being served with a nonsense region — which is what a
/// negative width used to reach, wrapping the stride event into a value no
/// buffer could match.
fn clamp_region(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    size: Size<i32, Physical>,
) -> Rectangle<i32, Physical> {
    let x1 = (x as i64).max(0);
    let y1 = (y as i64).max(0);
    let x2 = (x as i64).saturating_add(width as i64).min(size.w as i64);
    let y2 = (y as i64).saturating_add(height as i64).min(size.h as i64);
    // Both differences are checked before they become sizes, because smithay
    // refuses to build a negative one — and "nothing of the request lies on
    // the output" is this function's answer for exactly those.
    let width = x2 - x1;
    let height = y2 - y1;
    if width <= 0 || height <= 0 {
        return Rectangle::default();
    }
    // Bounded by the output's own size, so these always fit back into `i32`.
    Rectangle::new(
        (x1 as i32, y1 as i32).into(),
        (width as u32 as i32, height as u32 as i32).into(),
    )
}

/// The largest frame this will offer a client as shared memory, in bytes.
///
/// The same 512 MiB the screencast path uses, and far past an 8K frame. The
/// point is that a headless or custom mode can name dimensions whose packed
/// byte count no longer fits the `u32` stride the protocol carries.
const MAX_CAPTURE_BYTES: i64 = 512 << 20;

/// The `zwlr_screencopy_frame_v1.buffer` values for `size`, or `None` when the
/// frame cannot be described or served.
///
/// `width * 4` and `stride * height` used to be unchecked: the first wraps a
/// `u32` above a billion pixels wide, and the second is the byte count behind
/// the copy. Both dimensions are checked back into the protocol's `u32` too.
fn shm_buffer_layout(size: Size<i32, Physical>) -> Option<(u32, u32, u32)> {
    let width = u32::try_from(size.w).ok()?;
    let height = u32::try_from(size.h).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let stride = width.checked_mul(4)?;
    let total = i64::from(stride).checked_mul(i64::from(height))?;
    if total > MAX_CAPTURE_BYTES {
        return None;
    }
    Some((width, height, stride))
}

/// Wire the dispatch into a compositor state.
#[macro_export]
macro_rules! delegate_screencopy {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1: ()
        ] => $crate::screencopy::ScreencopyState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1: ()
        ] => $crate::screencopy::ScreencopyState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1: $crate::screencopy::FrameState
        ] => $crate::screencopy::ScreencopyState);
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clamp(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Physical> {
        clamp_region(x, y, width, height, Size::from((1920, 1080)))
    }

    #[test]
    fn a_request_inside_the_output_is_untouched() {
        let region = clamp(10, 20, 800, 600);
        assert_eq!(region.loc, (10, 20).into());
        assert_eq!(region.size, (800, 600).into());
    }

    #[test]
    fn the_full_output_is_still_the_full_output() {
        assert_eq!(clamp(0, 0, 1920, 1080).size, (1920, 1080).into());
    }

    #[test]
    fn extents_past_the_far_edge_are_cut_to_it() {
        let region = clamp(1000, 500, 5000, 5000);
        assert_eq!(region.loc, (1000, 500).into());
        assert_eq!(region.size, (920, 580).into());

        // Overhanging on the top left as well: the origin moves in and the
        // size shrinks by as much.
        let region = clamp(-100, -100, 300, 300);
        assert_eq!(region.loc, (0, 0).into());
        assert_eq!(region.size, (200, 200).into());
    }

    #[test]
    fn wire_extremes_never_wrap() {
        // `i32::MAX` everywhere is what a hostile or merely buggy client
        // sends. The old path handed these straight into a rectangle whose
        // stride event wrapped a negative width; these must all stay
        // non-negative and in bounds.
        let region = clamp(i32::MAX, i32::MAX, i32::MAX, i32::MAX);
        assert!(region.is_empty());

        let region = clamp(i32::MIN, i32::MIN, i32::MIN, i32::MIN);
        assert!(region.is_empty());

        // Origin past the far edge with an ordinary extent.
        assert!(clamp(1920, 1080, 100, 100).is_empty());
        assert!(clamp(1919, 1079, 2, 2).size == (1, 1).into());
    }

    #[test]
    fn zero_and_negative_extents_are_empty_not_inverted() {
        assert!(clamp(10, 10, 0, 100).is_empty());
        assert!(clamp(10, 10, 100, 0).is_empty());
        assert!(clamp(10, 10, -5, 100).is_empty());
        assert!(clamp(10, 10, 100, -5).is_empty());
    }

    #[test]
    fn buffer_event_arithmetic_is_checked() {
        assert_eq!(
            shm_buffer_layout(Size::from((1920, 1080))),
            Some((1920, 1080, 7680))
        );
        // No extent, or an extent that cannot become a `u32` field.
        assert_eq!(shm_buffer_layout(Size::from((0, 1080))), None);
        assert_eq!(shm_buffer_layout(Size::from((i32::MAX, 1))), None);
        // 8K is under the byte bound; a 16384-square frame is not.
        assert!(shm_buffer_layout(Size::from((7680, 4320))).is_some());
        assert_eq!(shm_buffer_layout(Size::from((16384, 16384))), None);
    }

    #[test]
    fn an_output_with_no_mode_clamps_everything_to_empty() {
        let region = clamp_region(0, 0, 100, 100, Size::from((0, 0)));
        assert!(region.is_empty());
    }

    // Wire-level failure paths, driven over a real socketpair against the
    // real dispatch above. The unit tests pin the arithmetic; these pin
    // what the client is told (and what it is *not* told) when a copy
    // cannot be served: a removed output, a `queue_copy` refusal, a
    // second copy on one frame, and a buffer smaller than the frame.
    // In every case the answer on the wire is the protocol's `failed`
    // (or its protocol error), never silence and never a panic.
    mod wire {
        use super::*;
        use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::time::Duration;

        use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
        use smithay::reexports::wayland_server::{
            backend::ClientData, protocol::wl_buffer::WlBuffer, protocol::wl_shm,
        };
        use smithay::utils::Transform;
        use smithay::wayland::buffer::BufferHandler;
        use smithay::wayland::compositor::{
            CompositorClientState, CompositorHandler, CompositorState,
        };
        use smithay::wayland::shm::{ShmHandler, ShmState};
        use wayland_client::protocol::{
            wl_buffer as client_buffer, wl_compositor, wl_output, wl_registry, wl_shm as shm_c,
            wl_shm_pool, wl_surface as client_surface,
        };
        use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
        use wayland_protocols_wlr::screencopy::v1::client::{
            zwlr_screencopy_frame_v1 as frame_c, zwlr_screencopy_manager_v1 as manager_c,
        };

        #[derive(Default)]
        struct TestClientData {
            compositor_state: CompositorClientState,
        }

        impl ClientData for TestClientData {}

        /// A shared-memory file of this harness's own.
        ///
        /// `cargo test` runs these tests as threads of one process, so a path
        /// keyed on the pid alone is a path every test writes through: one
        /// harness truncating it while another maps a buffer from it turns a
        /// size assertion into a flake, and one `Drop` deletes the file out
        /// from under the rest. The counter keeps each harness to its file.
        fn scratch_shm_path() -> std::path::PathBuf {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            std::env::temp_dir().join(format!(
                "viewport-screencopy-unit-{}-{}.shm",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
        }

        /// What the recording handler should do with a copy request.
        #[derive(Clone, Copy, PartialEq)]
        enum CopyOutcome {
            /// Record the copy and serve it: `finish` sends the `ready` a
            /// successful copy ends with.
            Queue,
            /// Refuse it, as an import or backend failure would.
            Fail,
        }

        struct TestState {
            compositor_state: CompositorState,
            shm_state: ShmState,
            copied: usize,
            outcome: CopyOutcome,
        }

        impl CompositorHandler for TestState {
            fn compositor_state(&mut self) -> &mut CompositorState {
                &mut self.compositor_state
            }

            fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
                &client
                    .get_data::<TestClientData>()
                    .expect("test client data")
                    .compositor_state
            }

            fn commit(
                &mut self,
                _surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
            ) {
            }
        }

        impl BufferHandler for TestState {
            fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
        }

        impl ShmHandler for TestState {
            fn shm_state(&self) -> &ShmState {
                &self.shm_state
            }
        }

        impl smithay::wayland::output::OutputHandler for TestState {}

        impl ScreencopyHandler for TestState {
            fn queue_copy(
                &mut self,
                frame: &ZwlrScreencopyFrameV1,
                state: &FrameState,
                buffer: &WlBuffer,
                with_damage: bool,
            ) -> Result<(), String> {
                self.copied += 1;
                if self.outcome == CopyOutcome::Fail {
                    return Err(format!("import failed for {buffer:?}"));
                }
                // A real handler composites the output offscreen and blits it
                // into `buffer` here; this one has no renderer, so the serve is
                // the `ready` that follows a successful copy — which is what
                // the client is owed either way, and what a frame requested
                // after a failed one has to reach.
                finish(frame, state.region, with_damage);
                Ok(())
            }
        }

        smithay::delegate_dispatch2!(TestState);
        crate::delegate_screencopy!(TestState);

        #[derive(Default, Clone)]
        struct Capture {
            width: i32,
            height: i32,
            stride: i32,
            answered_buffer: bool,
            ready: bool,
            failed: bool,
            damage: Option<(u32, u32, u32, u32)>,
        }

        #[derive(Default)]
        struct ClientSide {
            compositor: Option<wl_compositor::WlCompositor>,
            shm: Option<shm_c::WlShm>,
            screencopy: Option<manager_c::ZwlrScreencopyManagerV1>,
            outputs: Vec<wl_output::WlOutput>,
            captures: std::collections::HashMap<wayland_client::backend::ObjectId, Capture>,
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for ClientSide {
            fn event(
                state: &mut Self,
                registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _: &(),
                _: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                let wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } = event
                else {
                    return;
                };
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor = Some(registry.bind(name, version.min(6), qh, ()))
                    }
                    "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
                    "zwlr_screencopy_manager_v1" => {
                        state.screencopy = Some(registry.bind(name, version.min(3), qh, ()))
                    }
                    "wl_output" => {
                        state
                            .outputs
                            .push(registry.bind(name, version.min(4), qh, ()));
                    }
                    _ => {}
                }
            }
        }

        wayland_client::delegate_noop!(ClientSide: ignore wl_compositor::WlCompositor);
        wayland_client::delegate_noop!(ClientSide: ignore shm_c::WlShm);
        wayland_client::delegate_noop!(ClientSide: ignore wl_shm_pool::WlShmPool);
        wayland_client::delegate_noop!(ClientSide: ignore client_surface::WlSurface);
        wayland_client::delegate_noop!(ClientSide: ignore wl_output::WlOutput);
        wayland_client::delegate_noop!(ClientSide: ignore client_buffer::WlBuffer);
        wayland_client::delegate_noop!(
            ClientSide: ignore manager_c::ZwlrScreencopyManagerV1
        );

        impl Dispatch<frame_c::ZwlrScreencopyFrameV1, ()> for ClientSide {
            fn event(
                state: &mut Self,
                frame: &frame_c::ZwlrScreencopyFrameV1,
                event: frame_c::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                let Some(capture) = state.captures.get_mut(&frame.id()) else {
                    return;
                };
                match event {
                    frame_c::Event::Buffer {
                        width,
                        height,
                        stride,
                        ..
                    } => {
                        capture.width = width as i32;
                        capture.height = height as i32;
                        capture.stride = stride as i32;
                        capture.answered_buffer = true;
                    }
                    frame_c::Event::Ready { .. } => capture.ready = true,
                    frame_c::Event::Failed => capture.failed = true,
                    frame_c::Event::Damage {
                        x,
                        y,
                        width,
                        height,
                    } => capture.damage = Some((x, y, width, height)),
                    _ => {}
                }
            }
        }

        struct Harness {
            display: smithay::reexports::wayland_server::Display<TestState>,
            state: TestState,
            output: Output,
            global: smithay::reexports::wayland_server::backend::GlobalId,
            connection: Connection,
            queue: EventQueue<ClientSide>,
            client: ClientSide,
            file: std::fs::File,
            shm_path: std::path::PathBuf,
        }

        fn test_output(name: &str) -> Output {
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
                size: (64, 48).into(),
                refresh: 60_000,
            };
            output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                Some(smithay::output::Scale::Integer(1)),
                Some((0, 0).into()),
            );
            output.set_preferred(mode);
            output
        }

        impl Harness {
            fn new(outcome: CopyOutcome) -> Self {
                let display = smithay::reexports::wayland_server::Display::<TestState>::new()
                    .expect("test display");
                let mut dh = display.handle();
                let compositor_state = CompositorState::new::<TestState>(&dh);
                let shm_state = ShmState::new::<TestState>(&dh, vec![wl_shm::Format::Xrgb8888]);
                let _ = ScreencopyState::new::<TestState>(&dh);
                let output = test_output("UNIT-1");
                let global = output.create_global::<TestState>(&dh);
                let state = TestState {
                    compositor_state,
                    shm_state,
                    copied: 0,
                    outcome,
                };

                let (server_stream, client_stream) = UnixStream::pair().expect("unix stream pair");
                dh.insert_client(server_stream, Arc::new(TestClientData::default()))
                    .expect("insert client");

                let connection = Connection::from_socket(client_stream).expect("client connection");
                let queue = connection.new_event_queue();
                let qh = queue.handle();
                connection.display().get_registry(&qh, ());
                let client = ClientSide::default();
                let shm_path = scratch_shm_path();
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&shm_path)
                    .expect("open shm backing");
                let _ = std::fs::remove_file(&shm_path);

                let mut harness = Self {
                    display,
                    state,
                    output,
                    global,
                    connection,
                    queue,
                    client,
                    file,
                    shm_path,
                };
                harness.pump();
                harness.state.copied = 0;
                harness.client.captures.clear();
                harness
            }

            fn pump(&mut self) {
                for _ in 0..16 {
                    let _ = self.connection.flush();
                    let _ = self.display.dispatch_clients(&mut self.state);
                    let _ = self.display.flush_clients();
                    // A would-block read is the ordinary case: nothing has
                    // arrived since the last round. The dispatch above is
                    // what makes progress; this only drains the socket.
                    if let Some(guard) = self.connection.prepare_read() {
                        let _ = guard.read();
                    }
                    let _ = self.queue.dispatch_pending(&mut self.client);
                }
            }

            fn pump_until(&mut self, done: impl Fn(&ClientSide) -> bool) {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    self.pump();
                    if done(&self.client) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }

            fn first_output(&self) -> wl_output::WlOutput {
                self.client
                    .outputs
                    .first()
                    .cloned()
                    .expect("an output global to capture")
            }

            fn capture_output(&mut self) -> frame_c::ZwlrScreencopyFrameV1 {
                let qh = self.queue.handle();
                let manager = self.client.screencopy.as_ref().expect("screencopy manager");
                let frame = manager.capture_output(0, &self.first_output(), &qh, ());
                self.client.captures.insert(frame.id(), Capture::default());
                self.pump_until(|c| {
                    c.captures
                        .get(&frame.id())
                        .is_some_and(|cap| cap.answered_buffer || cap.failed)
                });
                frame
            }

            fn capture_region(
                &mut self,
                x: i32,
                y: i32,
                width: i32,
                height: i32,
            ) -> frame_c::ZwlrScreencopyFrameV1 {
                let qh = self.queue.handle();
                let manager = self.client.screencopy.as_ref().expect("screencopy manager");
                let frame = manager.capture_output_region(
                    0,
                    &self.first_output(),
                    x,
                    y,
                    width,
                    height,
                    &qh,
                    (),
                );
                self.client.captures.insert(frame.id(), Capture::default());
                self.pump_until(|c| {
                    c.captures
                        .get(&frame.id())
                        .is_some_and(|cap| cap.answered_buffer || cap.failed)
                });
                frame
            }

            fn capture(&self, frame: &frame_c::ZwlrScreencopyFrameV1) -> Capture {
                self.client
                    .captures
                    .get(&frame.id())
                    .cloned()
                    .expect("the capture was registered")
            }

            /// A shm buffer of `width` x `height` at the frame's stride.
            fn shm_buffer(
                &mut self,
                width: i32,
                height: i32,
                stride: i32,
            ) -> client_buffer::WlBuffer {
                use std::io::{Seek, SeekFrom, Write};
                let len = (stride * height) as usize;
                self.file.set_len(len as u64).expect("size shm backing");
                let _ = self.file.seek(SeekFrom::Start(0));
                self.file
                    .write_all(&vec![0xffu8; len])
                    .expect("write shm backing");
                let _ = self.file.seek(SeekFrom::Start(0));
                let qh = self.queue.handle();
                let pool = self.client.shm.as_ref().expect("wl_shm").create_pool(
                    unsafe { BorrowedFd::borrow_raw(self.file.as_fd().as_raw_fd()) },
                    len as i32,
                    &qh,
                    (),
                );
                let buffer =
                    pool.create_buffer(0, width, height, stride, shm_c::Format::Xrgb8888, &qh, ());
                pool.destroy();
                buffer
            }

            /// The output goes away: every strong `Output` handle is dropped
            /// and the global is removed, exactly as an unplug leaves it. The
            /// client's bound `wl_output` proxy stays alive on its side.
            fn remove_output(&mut self) {
                let dh = self.display.handle();
                dh.remove_global::<TestState>(self.global.clone());
                self.output = gone_output();
                self.pump();
            }

            fn set_outcome(&mut self, outcome: CopyOutcome) {
                self.state.outcome = outcome;
            }
        }

        impl Drop for Harness {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.shm_path);
            }
        }

        #[test]
        fn capture_output_on_a_removed_output_fails_the_frame() {
            let mut harness = Harness::new(CopyOutcome::Queue);
            harness.remove_output();

            let frame = harness.capture_output();
            let capture = harness.capture(&frame);
            assert!(capture.failed, "a removed output must fail, not wedge");
            assert!(
                !capture.answered_buffer,
                "no buffer may be offered for a gone output"
            );
            assert_eq!(
                harness.state.copied, 0,
                "nothing may be queued for a gone output"
            );
        }

        #[test]
        fn capture_output_region_on_a_removed_output_fails_the_frame() {
            let mut harness = Harness::new(CopyOutcome::Queue);
            harness.remove_output();

            let frame = harness.capture_region(0, 0, 32, 24);
            let capture = harness.capture(&frame);
            assert!(capture.failed, "a removed output must fail, not wedge");
            assert!(
                !capture.answered_buffer,
                "no buffer may be offered for a gone output"
            );
            assert_eq!(
                harness.state.copied, 0,
                "nothing may be queued for a gone output"
            );
        }

        #[test]
        fn a_failed_queue_copy_fails_the_frame() {
            let mut harness = Harness::new(CopyOutcome::Fail);

            let frame = harness.capture_output();
            let capture = harness.capture(&frame);
            assert!(
                capture.answered_buffer,
                "the frame must be offered a buffer first"
            );
            let (buffer, _fd) = {
                let b = harness.shm_buffer(capture.width, capture.height, capture.stride);
                (b, ())
            };
            frame.copy(&buffer);
            harness.pump_until(|c| {
                c.captures
                    .get(&frame.id())
                    .is_some_and(|cap| cap.failed || cap.ready)
            });
            let capture = harness.capture(&frame);
            assert!(capture.failed, "a refused copy must fail the frame");
            assert!(!capture.ready, "a refused copy must never claim ready");
        }

        #[test]
        fn a_second_copy_after_failure_is_refused() {
            let mut harness = Harness::new(CopyOutcome::Fail);

            let frame = harness.capture_output();
            let capture = harness.capture(&frame);
            let buffer = harness.shm_buffer(capture.width, capture.height, capture.stride);
            frame.copy(&buffer);
            harness.pump_until(|c| c.captures.get(&frame.id()).is_some_and(|cap| cap.failed));
            assert!(harness.capture(&frame).failed);

            // The frame was failed once; a second copy on it is the
            // protocol's `already_used` error, not a second serving attempt
            // and not a second `failed`.
            frame.copy(&buffer);
            harness.pump_until(|_| false);
            assert_eq!(
                harness.state.copied, 1,
                "the second copy must not reach the handler"
            );
            assert!(
                harness.connection.protocol_error().is_some(),
                "the second copy must cost the client its connection"
            );
        }

        #[test]
        fn an_undersized_buffer_fails_the_frame_without_serving() {
            let mut harness = Harness::new(CopyOutcome::Queue);

            let frame = harness.capture_output();
            let capture = harness.capture(&frame);
            assert!(
                capture.answered_buffer,
                "the frame must be offered a buffer first"
            );
            // Half the frame's height, at the frame's stride: a legal buffer
            // to create, and too small for the copy.
            let buffer = harness.shm_buffer(capture.width, capture.height / 2, capture.stride);
            frame.copy(&buffer);
            harness.pump_until(|c| {
                c.captures
                    .get(&frame.id())
                    .is_some_and(|cap| cap.failed || cap.ready)
            });
            let capture = harness.capture(&frame);
            assert!(capture.failed, "an undersized buffer must fail the frame");
            assert!(!capture.ready, "an undersized copy must never claim ready");
            assert_eq!(
                harness.state.copied, 0,
                "an undersized copy must not be queued"
            );
        }

        #[test]
        fn a_frame_after_a_failed_one_is_still_served() {
            let mut harness = Harness::new(CopyOutcome::Fail);

            let dead = harness.capture_output();
            let capture = harness.capture(&dead);
            let buffer = harness.shm_buffer(capture.width, capture.height, capture.stride);
            dead.copy(&buffer);
            harness.pump_until(|c| c.captures.get(&dead.id()).is_some_and(|cap| cap.failed));
            assert!(harness.capture(&dead).failed, "the first frame must fail");

            // The failure was that frame's, not the output's: the same
            // output still offers a buffer, and the next frame is served
            // rather than the session staying stuck on the one that failed.
            harness.set_outcome(CopyOutcome::Queue);
            let live = harness.capture_output();
            let capture = harness.capture(&live);
            assert!(
                capture.answered_buffer,
                "a frame after a failed one must be offered a buffer"
            );
            assert!(
                !capture.failed,
                "the next frame must not inherit the failure"
            );
            let (width, height, stride) = (capture.width, capture.height, capture.stride);
            let buffer = harness.shm_buffer(width, height, stride);
            live.copy_with_damage(&buffer);
            harness.pump_until(|c| {
                c.captures
                    .get(&live.id())
                    .is_some_and(|cap| cap.ready || cap.failed)
            });
            let capture = harness.capture(&live);
            assert!(capture.ready, "a frame after a failed one must be served");
            assert!(!capture.failed, "the served frame must not also fail");
            assert_eq!(
                capture.damage,
                Some((0, 0, width as u32, height as u32)),
                "copy_with_damage must damage the whole region it copied"
            );
        }
    }
}
