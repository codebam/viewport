// SPDX-License-Identifier: MIT
//
// The Rust side of the WPEPlatform shim.
//
// Everything intricate about GObject subclassing lives in shim/viewport-shim.c
// and stops there. What crosses this boundary is a callback and a plain struct
// of dma-buf fds — no GObject, no refcounting, nothing that has to be got
// right twice.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};

use crate::{Frame, Plane};

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ShimFrame {
    width: u32,
    height: u32,
    format: u32,
    modifier: u64,

    n_planes: u32,
    fds: [i32; 4],
    offsets: [u32; 4],
    strides: [u32; 4],

    fence_fd: i32,
    token: *mut c_void,
}

#[repr(C)]
struct ShimCallbacks {
    user: *mut c_void,
    render_frame: Option<unsafe extern "C" fn(*mut c_void, *const ShimFrame) -> bool>,
}

#[repr(C)]
struct ShimDisplayConfig {
    primary_node: *const c_char,
    render_node: *const c_char,
    format_codes: *const u32,
    format_modifiers: *const u64,
    n_formats: u32,
}

enum ShimDisplay {}

extern "C" {
    fn viewport_shim_display_new(
        config: *const ShimDisplayConfig,
        callbacks: *const ShimCallbacks,
        error_out: *mut *mut c_char,
    ) -> *mut ShimDisplay;
    fn viewport_shim_display_free(display: *mut ShimDisplay);
    fn viewport_shim_display_handle(display: *mut ShimDisplay) -> *mut c_void;
    fn viewport_shim_frame_done(display: *mut ShimDisplay, token: *mut c_void);
    fn viewport_shim_display_resize(display: *mut ShimDisplay, width: u32, height: u32);
    fn viewport_shim_display_show(display: *mut ShimDisplay);
    fn viewport_shim_pointer_motion(
        display: *mut ShimDisplay,
        time_msec: u32,
        x: f64,
        y: f64,
        modifiers: u32,
    );
    fn viewport_shim_pointer_button(
        display: *mut ShimDisplay,
        time_msec: u32,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
        modifiers: u32,
    );
    fn viewport_shim_pointer_axis(
        display: *mut ShimDisplay,
        time_msec: u32,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        precise: bool,
        modifiers: u32,
    );
    fn viewport_shim_keyboard_key(
        display: *mut ShimDisplay,
        time_msec: u32,
        keycode: u32,
        keysym: u32,
        pressed: bool,
        modifiers: u32,
    );
    fn viewport_shim_string_free(string: *mut c_char);
}

/// What a frame arriving from WebKit is handed to.
///
/// Called on the thread driving the GLib main context, which is the
/// compositor's own thread — so there is no synchronisation here and none is
/// needed.
pub trait FrameSink: Send {
    /// Take a frame. Returning false fails the frame, which WebKit treats as
    /// a rendering error rather than a dropped update.
    fn frame(&mut self, frame: Frame, token: FrameToken) -> bool;
}

/// Which web process a [`FrameToken`] belongs to.
///
/// A token names a `WPEBuffer` minted by one web process; when that process
/// dies the pool behind the buffer is gone, and passing the token back to the
/// shim would release into freed memory. The counter is bumped exactly then —
/// on the web thread, when WebKit reports the process terminated — so anything
/// still holding a token minted earlier can tell it is dead weight and drop it
/// rather than hand it back. This is the same verdict the crash handler gives
/// the frames still in the mailbox, extended to the ones the compositor had
/// already taken before the crash ran.
#[derive(Clone, Default)]
pub struct FrameGeneration(Arc<AtomicU64>);

impl FrameGeneration {
    /// The generation frames are minted under now.
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Retire every frame minted until now, because the web process that
    /// minted them is gone.
    pub fn bump(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// A frame that has been handed over but not yet presented.
///
/// WebKit will not paint the next frame until this is returned, which is what
/// keeps the shell's paint rate on vblank instead of free-running. Dropping it
/// without acknowledging stalls the engine permanently, so it is not `Drop`:
/// it has to be passed back explicitly — while the web process that minted it
/// is still alive. Its [`FrameToken::generation`] says which process that was;
/// once that generation has been bumped the pool behind the token is gone and
/// passing it back would be a call into freed memory, so the web thread drops
/// those instead (`crates/viewport/src/shell.rs`, `Crashes::terminated`). What
/// is dropped there is a leak of a handle whose owner is already gone, which
/// costs nothing — a dead engine has no frame clock left to stall.
#[derive(Debug)]
pub struct FrameToken {
    ptr: *mut c_void,
    /// The [`FrameGeneration`] the buffer was minted under. Compared, never
    /// dereferenced.
    generation: u64,
}

impl FrameToken {
    /// The underlying `WPEBuffer`, for the release call in
    /// [`crate::webkit::WebView::frame_release`].
    pub fn as_ptr(&self) -> *mut c_void {
        self.ptr
    }

    /// Which web process minted this buffer. A token is only good for the
    /// generation it names; see [`FrameGeneration`].
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Wrap a handle again, for an acknowledgement that does not own it.
    ///
    /// Acknowledging a frame and releasing it are different things: the first
    /// says it reached the screen and leaves the buffer on loan, the second
    /// gives the buffer back. Only the second consumes the token. With the
    /// engine on its own thread the acknowledgement has to be sent as a
    /// message, and a message owns what it carries — so this exists to make a
    /// second handle to a buffer the caller is still holding.
    ///
    /// # Safety
    ///
    /// The pointer must be one this type handed out, and the buffer must not
    /// have been released. Two tokens for one buffer must not both be passed
    /// to `frame_release`.
    pub unsafe fn from_ptr(ptr: *mut c_void, generation: u64) -> Self {
        Self { ptr, generation }
    }
}

// SAFETY: the pointer is an opaque WPEBuffer handle that is only ever passed
// back to the shim on the same thread that produced it.
unsafe impl Send for FrameToken {}

/// What `render_frame` is handed through `ShimCallbacks::user`: the sink, and
/// the generation every token it produces is stamped with.
struct SinkUser {
    // Double-boxed so the trait object is one thin pointer that survives
    // being cast through `void *`.
    sink: Box<Box<dyn FrameSink>>,
    generation: FrameGeneration,
}

/// A WPE display, subclassed in C, driving one web view.
pub struct Display {
    inner: *mut ShimDisplay,
    /// The callback state handed to the shim as `ShimCallbacks::user`.
    ///
    /// Owned through a raw pointer rather than a `Box`: the shim stores this
    /// address for the life of the display and calls through it from C, so a
    /// Rust `Box` would alias a pointer whose allocation it could move or
    /// uniquely borrow. It is reclaimed in [`Drop`].
    user: *mut SinkUser,
}

impl Display {
    /// Create the display.
    ///
    /// `render_node` must be the node backing the compositor's renderer.
    /// WebKit allocates on the device it is told about, and a buffer from
    /// another device cannot be imported — it fails at import time, long after
    /// the mistake.
    ///
    /// Both nodes are required. `wpe_drm_device_new` asserts on a NULL primary
    /// node, and a GLib assertion is a warning rather than a failure: the
    /// display comes back with no device at all and fails to connect later,
    /// for a reason that looks nothing like the cause.
    ///
    /// `formats` is what WebKit may choose from. Offering a format the
    /// compositor cannot import produces a shell that never appears.
    pub fn new(
        primary_node: &Path,
        render_node: &Path,
        formats: &[(u32, u64)],
        sink: Box<dyn FrameSink>,
    ) -> Result<Self> {
        let render = CString::new(render_node.as_os_str().as_encoded_bytes())
            .map_err(|_| anyhow!("the render node path contains a nul byte"))?;
        let primary = CString::new(primary_node.as_os_str().as_encoded_bytes())
            .map_err(|_| anyhow!("the primary node path contains a nul byte"))?;

        let codes: Vec<u32> = formats.iter().map(|(code, _)| *code).collect();
        let modifiers: Vec<u64> = formats.iter().map(|(_, modifier)| *modifier).collect();

        // The sink is double-boxed inside `SinkUser`, so the trait object is
        // one thin pointer that survives being cast through `void *`, and the
        // generation rides along where the callback can stamp it on the tokens
        // it mints.
        //
        // `Box::into_raw` hands the allocation to the shim: it stores this
        // pointer and calls through it for as long as the display lives, so
        // keeping a `Box` here would alias it. `Drop` reconstructs the `Box`
        // to free it.
        let user = Box::into_raw(Box::new(SinkUser {
            sink: Box::new(sink),
            generation: FrameGeneration::default(),
        }));

        let config = ShimDisplayConfig {
            primary_node: primary.as_ptr(),
            render_node: render.as_ptr(),
            format_codes: codes.as_ptr(),
            format_modifiers: modifiers.as_ptr(),
            n_formats: codes.len() as u32,
        };
        let callbacks = ShimCallbacks {
            user: user.cast(),
            render_frame: Some(render_frame),
        };

        let mut error: *mut c_char = std::ptr::null_mut();
        // SAFETY: every pointer in `config` outlives this call, and the shim
        // copies what it needs.
        let inner = unsafe { viewport_shim_display_new(&config, &callbacks, &mut error) };

        if inner.is_null() {
            // SAFETY: the shim returned no display, so it never stored `user`;
            // the allocation from `Box::into_raw` is ours to free.
            unsafe { drop(Box::from_raw(user)) };
            let message = if error.is_null() {
                "the display could not be created".to_owned()
            } else {
                // SAFETY: the shim promises a nul-terminated string it
                // allocated, freed with its own free function.
                let owned = unsafe { CStr::from_ptr(error) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { viewport_shim_string_free(error) };
                owned
            };
            return Err(anyhow!(message));
        }

        Ok(Self { inner, user })
    }

    /// A handle to the generation its frame tokens are stamped with.
    ///
    /// Two halves of the shell keep one each: the crash sink bumps it when the
    /// web process dies, and the command loop drops frame commands whose token
    /// was minted before then. See [`FrameGeneration`].
    pub fn generation(&self) -> FrameGeneration {
        // SAFETY: `user` is owned by this display and non-null for its whole
        // life; the shim only dereferences it on the same thread inside
        // `render_frame`, never concurrently with this call.
        unsafe { (*self.user).generation.clone() }
    }

    /// The `WPEDisplay` pointer, for handing to `webkit_web_view_new`.
    pub fn handle(&self) -> *mut c_void {
        // SAFETY: `inner` is non-null for the lifetime of `self`.
        unsafe { viewport_shim_display_handle(self.inner) }
    }

    /// Acknowledge a frame: it reached the screen, so the frame clock may
    /// schedule the next paint.
    ///
    /// Does not give the buffer back — see [`Display::frame_release`]. The
    /// texture sampling it is usually still on screen at this point.
    pub fn frame_done(&self, token: &FrameToken) {
        // SAFETY: the token came from this display's own callback.
        unsafe { viewport_shim_frame_done(self.inner, token.ptr) };
    }

    pub fn resize(&self, width: u32, height: u32) {
        // SAFETY: as above.
        unsafe { viewport_shim_display_resize(self.inner, width, height) };
    }

    /// Map the view and focus it.
    ///
    /// Required before WebKit paints anything. An unmapped view produces no
    /// frames, which looks exactly like a page that loaded and did nothing.
    pub fn show(&self) {
        // SAFETY: as above.
        unsafe { viewport_shim_display_show(self.inner) };
    }

    /// The pointer moved, in the layout's own coordinates.
    ///
    /// A negative position is a leave — the pointer moved onto a client
    /// window — and has to be sent, or a `:hover` state stays lit under
    /// whatever the pointer went to.
    pub fn pointer_motion(&self, time_msec: u32, x: f64, y: f64, modifiers: u32) {
        // SAFETY: as above.
        unsafe { viewport_shim_pointer_motion(self.inner, time_msec, x, y, modifiers) };
    }

    pub fn pointer_button(
        &self,
        time_msec: u32,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
        modifiers: u32,
    ) {
        // SAFETY: as above.
        unsafe {
            viewport_shim_pointer_button(self.inner, time_msec, x, y, button, pressed, modifiers)
        };
    }

    // Eight, because the C entry point in `shim/viewport-shim.c` takes eight.
    // Bundling them into a struct here would mean unpacking it again one line
    // later, and the wrapper is worth more when it reads like the thing it
    // wraps.
    #[allow(clippy::too_many_arguments)]
    pub fn pointer_axis(
        &self,
        time_msec: u32,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        precise: bool,
        modifiers: u32,
    ) {
        // SAFETY: as above.
        unsafe {
            viewport_shim_pointer_axis(self.inner, time_msec, x, y, dx, dy, precise, modifiers)
        };
    }

    pub fn keyboard_key(
        &self,
        time_msec: u32,
        keycode: u32,
        keysym: u32,
        pressed: bool,
        modifiers: u32,
    ) {
        // SAFETY: as above.
        unsafe {
            viewport_shim_keyboard_key(self.inner, time_msec, keycode, keysym, pressed, modifiers)
        };
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: called once, and nothing uses `inner` or `user` afterwards.
        // The display is released first so no callback can run against the
        // sink while it is being freed.
        unsafe {
            viewport_shim_display_free(self.inner);
            drop(Box::from_raw(self.user));
        }
    }
}

impl std::fmt::Debug for Display {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Display").finish_non_exhaustive()
    }
}

/// Duplicate a frame's plane fds out of the callback's borrowed `ShimFrame`.
///
/// Returns `None` for a frame that cannot be admitted: no planes, more planes
/// than [`ShimFrame`] carries, a negative fd — which is not a valid
/// `BorrowedFd` and would be immediate UB in `borrow_raw` — or a duplicate
/// that failed. The fds are borrowed for the duration of the callback, so
/// anything kept has to be duplicated. The `Vec` owns each clone made so far,
/// so every early return closes those clones exactly once and never closes
/// the shim's originals.
///
/// # Safety
///
/// Every non-negative fd in `raw` must be valid for the duration of the C
/// callback this runs in.
unsafe fn duplicate_planes(raw: &ShimFrame) -> Option<Vec<Plane>> {
    let n_planes = raw.n_planes as usize;
    if n_planes == 0 || n_planes > raw.fds.len() {
        tracing::error!(
            "a frame arrived with {n_planes} planes (expected 1..={}); dropping the frame",
            raw.fds.len()
        );
        return None;
    }

    let mut planes = Vec::with_capacity(n_planes);
    for i in 0..n_planes {
        let fd = raw.fds[i];
        if fd < 0 {
            tracing::error!("plane {i} of a frame has no fd ({fd}); dropping the frame");
            return None;
        }
        // SAFETY: `fd` is non-negative and valid for the callback's duration;
        // the clone is what outlives it.
        let borrowed = std::os::fd::BorrowedFd::borrow_raw(fd);
        match borrowed.try_clone_to_owned() {
            Ok(fd) => planes.push(Plane {
                fd,
                offset: raw.offsets[i],
                stride: raw.strides[i],
            }),
            Err(error) => {
                tracing::error!("could not duplicate plane {i}'s fd: {error}; dropping the frame");
                return None;
            }
        }
    }
    Some(planes)
}

/// The C callback. Everything unsafe about the boundary is confined here.
unsafe extern "C" fn render_frame(user: *mut c_void, frame: *const ShimFrame) -> bool {
    if user.is_null() || frame.is_null() {
        return false;
    }

    // A panic must not cross back into C, where unwinding is undefined.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The shim owns this allocation; use it through the raw pointer rather
        // than materialising a `&mut` to the whole `SinkUser`.
        let user = user.cast::<SinkUser>();
        let raw = &*frame;

        // SAFETY: `raw` is the `ShimFrame` the shim filled in for this
        // callback, and its fds are valid only for this call.
        let Some(planes) = duplicate_planes(raw) else {
            return false;
        };

        let fence = if raw.fence_fd >= 0 {
            // Borrowed for the callback's duration, like the plane fds; the
            // clone is what outlives it. A failed clone is not "no fence":
            // this frame may still be being painted into, and handing the
            // compositor a `None` here would let it read the buffer without
            // the wait the fence exists to provide. Fail the frame instead,
            // which WebKit answers by painting again.
            let borrowed = std::os::fd::BorrowedFd::borrow_raw(raw.fence_fd);
            match borrowed.try_clone_to_owned() {
                Ok(fence) => Some(fence),
                Err(error) => {
                    tracing::error!("could not duplicate the frame's fence fd: {error}");
                    return false;
                }
            }
        } else {
            None
        };

        // WebKit retains the `WPEBuffer` behind `raw.token`; Rust never unrefs
        // or frees that borrowed handle here. A sink that accepts the frame
        // takes its done/release obligation. A false return or unwind drops
        // only the owned fd clones while C takes the failed-frame path.
        (*user).sink.frame(
            Frame {
                planes,
                format: raw.format,
                modifier: raw.modifier,
                width: raw.width,
                height: raw.height,
                fence,
            },
            FrameToken {
                ptr: raw.token,
                // Stamped here, at minting: the buffer belongs to the web
                // process running now, and the token has to say so for a later
                // crash to be able to retire it. See `FrameGeneration`.
                generation: (*user).generation.current(),
            },
        )
    }));

    match result {
        Ok(accepted) => accepted,
        Err(_) => {
            tracing::error!("the frame handler panicked");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Discard;
    impl FrameSink for Discard {
        fn frame(&mut self, _frame: Frame, _token: FrameToken) -> bool {
            true
        }
    }

    /// A frame token is only good for the web process that minted it: the
    /// generation is stamped at minting and bumped when that process dies, so
    /// a token still held after the bump can be dropped instead of passed back
    /// to a pool that no longer exists.
    #[test]
    fn bumping_the_generation_retires_every_token_minted_before_it() {
        let generation = FrameGeneration::default();
        let minted = generation.current();
        // Clones are handles on the same counter, which is what lets the crash
        // sink bump the generation the command loop reads.
        let same = generation.clone();
        same.bump();
        assert_ne!(generation.current(), minted);
        assert_eq!(generation.current(), same.current());
    }

    fn empty_shim_frame() -> ShimFrame {
        ShimFrame {
            width: 1,
            height: 1,
            format: 0,
            modifier: 0,
            n_planes: 0,
            fds: [-1; 4],
            offsets: [0; 4],
            strides: [0; 4],
            fence_fd: -1,
            token: std::ptr::null_mut(),
        }
    }

    /// A frame with no planes is not a frame: admitting it would hand the
    /// compositor a buffer with nothing to sample.
    #[test]
    fn render_frame_refuses_a_frame_with_no_planes() {
        let raw = empty_shim_frame();
        // SAFETY: `empty_shim_frame` has no fds; `duplicate_planes` rejects
        // the zero-plane frame before touching any of them.
        assert!(unsafe { duplicate_planes(&raw) }.is_none());
    }

    /// A negative plane fd is not a borrowed fd — `BorrowedFd::borrow_raw` is
    /// UB on it (and asserts in debug builds) — so the frame is refused before
    /// it is constructed.
    #[test]
    fn render_frame_refuses_a_negative_plane_fd() {
        let mut raw = empty_shim_frame();
        raw.n_planes = 1;
        // fds stays [-1; 4]: `wpe_buffer_dma_buf_get_fd` can hand back -1.
        // SAFETY: `duplicate_planes` checks `fd >= 0` before calling
        // `borrow_raw`.
        assert!(unsafe { duplicate_planes(&raw) }.is_none());
    }

    /// More planes than `ShimFrame` has slots for cannot be represented; the
    /// frame is refused rather than silently truncated to four.
    #[test]
    fn render_frame_refuses_more_planes_than_it_can_carry() {
        let mut raw = empty_shim_frame();
        raw.n_planes = 5;
        // SAFETY: the count check runs before indexing `fds`.
        assert!(unsafe { duplicate_planes(&raw) }.is_none());
    }

    /// A frame with a real descriptor gets it duplicated, with its plane
    /// metadata intact.
    #[test]
    fn render_frame_duplicates_every_plane_fd() {
        use std::os::fd::AsRawFd as _;

        let file = std::fs::File::open("/dev/null").expect("a descriptor to duplicate");
        let mut raw = empty_shim_frame();
        raw.n_planes = 1;
        raw.fds[0] = file.as_raw_fd();
        raw.offsets[0] = 16;
        raw.strides[0] = 64;
        // SAFETY: `file` keeps the descriptor valid for the call.
        let planes = unsafe { duplicate_planes(&raw) }.expect("one plane");
        assert_eq!(planes.len(), 1);
        assert_eq!(planes[0].offset, 16);
        assert_eq!(planes[0].stride, 64);
    }

    /// Constructing a token for an acknowledgement keeps its pointer and the
    /// generation it was minted under; nothing here dereferences it.
    #[test]
    fn a_token_keeps_the_pointer_and_generation_it_was_wrapped_with() {
        let mut buffer = 0u8;
        let pointer = &mut buffer as *mut u8 as *mut c_void;
        // SAFETY: wrapping the pointer does not read through it, and no shim
        // call is made with the token.
        let token = unsafe { FrameToken::from_ptr(pointer, 7) };
        assert_eq!(token.as_ptr(), pointer);
        assert_eq!(token.generation(), 7);
    }

    /// The C callback fails the frame instead of dereferencing a null `user`
    /// or `frame` pointer handed across the FFI boundary.
    #[test]
    fn render_frame_refuses_a_null_user_or_frame() {
        // SAFETY: the callback checks both pointers before touching them.
        unsafe {
            assert!(!render_frame(std::ptr::null_mut(), std::ptr::null()));
        }
    }

    #[test]
    fn a_display_needs_a_render_node_that_exists() {
        // The shim only checks that a node was given; WPE checks the rest when
        // it connects. What matters here is that the error comes back as a
        // message rather than a crash.
        // XR24 (XRGB8888), linear. What matters is that the GObject
        // subclasses construct: a wrong vfunc table aborts inside GLib rather
        // than returning an error.
        let result = Display::new(
            Path::new("/dev/dri/card1"),
            Path::new("/dev/dri/renderD128"),
            &[(0x3432_4258, 0)],
            Box::new(Discard),
        );
        match result {
            Ok(display) => {
                assert!(!display.handle().is_null());
            }
            Err(e) => {
                eprintln!("no WPE display here ({e}); skipping");
            }
        }
    }
}
