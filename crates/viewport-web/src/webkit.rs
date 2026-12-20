// SPDX-License-Identifier: MIT
//
// The WebKit web view, in Rust.
//
// The C shim exists for GObject *subclassing* — filling a class struct's vfunc
// pointers, where the compiler checks the assignments. Creating an object and
// connecting a signal are not that, so they are here.
//
// No variadic FFI is involved, which is the thing that would have made this
// unpleasant. `g_object_new` is varargs, but `g_object_new_with_properties`
// takes arrays; `g_signal_connect` is a macro over `g_signal_connect_data`,
// which is an ordinary function. Both of those are what this uses.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, Result};

use crate::wpe::Display;

type GType = usize;
type GBool = i32;

/// `WebKitUserContentInjectedFrames`: all frames, so the guard script can
/// disable the handler in subframes. Values are from the public headers and
/// have been stable across WebKit 2.x.
const WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES: i32 = 0;
/// `WebKitUserScriptInjectionTime`: before the page's own scripts run.
const WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START: i32 = 0;

/// Whether a refused page-to-compositor message has already been logged.
static DROP_WARNED: AtomicBool = AtomicBool::new(false);

/// `GValue` is `{ GType; union[2] }` — 24 bytes on a 64-bit target.
///
/// Declared rather than bound because its layout is part of GObject's public
/// ABI and has been stable for the life of the library. `g_value_init` is what
/// actually initialises it; zeroing first is required.
#[repr(C)]
#[derive(Clone, Copy)]
struct GValue {
    g_type: GType,
    data: [u64; 2],
}

impl GValue {
    fn zeroed() -> Self {
        Self {
            g_type: 0,
            data: [0; 2],
        }
    }
}

#[repr(C)]
struct GError {
    domain: u32,
    code: i32,
    message: *mut c_char,
}

extern "C" {
    // GObject
    fn g_object_new_with_properties(
        object_type: GType,
        n_properties: u32,
        names: *const *const c_char,
        values: *const GValue,
    ) -> *mut c_void;
    fn g_object_unref(object: *mut c_void);
    fn g_object_get_type() -> GType;
    fn g_value_init(value: *mut GValue, g_type: GType) -> *mut GValue;
    fn g_value_set_object(value: *mut GValue, object: *mut c_void);
    fn g_value_unset(value: *mut GValue);
    fn g_signal_connect_data(
        instance: *mut c_void,
        detailed_signal: *const c_char,
        handler: Option<unsafe extern "C" fn()>,
        data: *mut c_void,
        destroy: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
        flags: u32,
    ) -> u64;
    fn g_signal_handler_disconnect(instance: *mut c_void, handler_id: u64);
    fn g_error_free(error: *mut GError);
    fn g_free(pointer: *mut c_void);

    // WPE
    fn wpe_display_connect(display: *mut c_void, error: *mut *mut GError) -> GBool;

    // WebKit
    fn webkit_web_view_get_type() -> GType;
    fn webkit_user_content_manager_new() -> *mut c_void;
    fn webkit_user_content_manager_register_script_message_handler(
        manager: *mut c_void,
        name: *const c_char,
        world_name: *const c_char,
    ) -> GBool;
    fn webkit_user_script_new(
        source: *const c_char,
        injected_frames: i32,
        injection_time: i32,
        allow_list: *const *const c_char,
        block_list: *const *const c_char,
    ) -> *mut c_void;
    fn webkit_user_script_unref(script: *mut c_void);
    fn webkit_user_content_manager_add_script(manager: *mut c_void, script: *mut c_void);
    fn webkit_web_view_load_uri(view: *mut c_void, uri: *const c_char);
    fn webkit_web_view_reload_bypass_cache(view: *mut c_void);
    fn webkit_web_view_get_uri(view: *mut c_void) -> *const c_char;
    fn webkit_web_view_get_wpe_view(view: *mut c_void) -> *mut c_void;
    fn wpe_view_buffer_released(view: *mut c_void, buffer: *mut c_void);
    fn webkit_web_view_get_settings(view: *mut c_void) -> *mut c_void;
    fn webkit_settings_set_enable_write_console_messages_to_stdout(
        settings: *mut c_void,
        enabled: GBool,
    );
    fn webkit_web_view_evaluate_javascript(
        view: *mut c_void,
        script: *const c_char,
        length: isize,
        world_name: *const c_char,
        source_uri: *const c_char,
        cancellable: *mut c_void,
        callback: Option<unsafe extern "C" fn()>,
        user_data: *mut c_void,
    );

    // JavaScriptCore
    fn jsc_value_is_string(value: *mut c_void) -> GBool;
    fn jsc_value_to_string(value: *mut c_void) -> *mut c_char;
    fn jsc_value_to_json(value: *mut c_void, indent: u32) -> *mut c_char;
}

/// What the page sends back.
pub trait MessageSink: Send {
    /// One `postMessage` from the shell, as JSON.
    fn message(&mut self, json: &str);
}

/// Why WebKit's web process went away.
///
/// The values are `WebKitWebProcessTerminationReason`, which is part of the
/// library's public ABI; anything unrecognised is treated as a crash, because
/// the recovery is the same and refusing to act on an enum variant added in a
/// later WebKit would leave the desktop dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    Crashed,
    ExceededMemoryLimit,
    TerminatedByApi,
}

impl Termination {
    fn from_raw(reason: u32) -> Self {
        match reason {
            1 => Self::ExceededMemoryLimit,
            2 => Self::TerminatedByApi,
            _ => Self::Crashed,
        }
    }

    /// Whether the compositor should try to bring the shell back.
    ///
    /// A crash or an OOM kill is something to recover from. A termination
    /// asked for through the API is not: something wanted the process gone,
    /// and reloading would fight it.
    pub fn is_recoverable(self) -> bool {
        !matches!(self, Self::TerminatedByApi)
    }
}

impl std::fmt::Display for Termination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Crashed => "the web process crashed",
            Self::ExceededMemoryLimit => "the web process exceeded its memory limit",
            Self::TerminatedByApi => "the web process was terminated by an API call",
        })
    }
}

/// Told when WebKit's web process dies.
///
/// The web process is not the compositor's process, so its death is survivable
/// — but nothing recovers on its own. WebKit leaves the view blank and stops
/// painting, which on a desktop whose entire UI is that view is
/// indistinguishable from a compositor that has hung.
pub trait CrashSink: Send {
    fn terminated(&mut self, reason: Termination);
}

/// What the `script-message-received` signal handler needs.
///
/// The signal carries no frame identity, so the handler is given the view too
/// and asks it for the current main-frame URI. The pointer is set immediately
/// after the view exists, before the handler can possibly fire.
struct MessageContext {
    sink: Box<Box<dyn MessageSink>>,
    view: *mut c_void,
}

/// What a reload of this view means, given what it is showing and whether it
/// was ever given a shell URL to go back to.
///
/// A document on the allowed shell origin is reloaded in place; anything else
/// — a page that navigated to a remote origin, WebKit's own error page
/// (`about:blank` or similar), or a view with nothing loaded at all — is not
/// something `webkit_web_view_reload_bypass_cache` brings back. The recovery
/// for those is a fresh load of the configured shell URL, which already
/// passed the origin policy when [`WebView::load`] took it. Refusing instead
/// (what `reload` used to do off-origin) left the desktop stranded on the
/// wrong document until the compositor restarted the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReloadAction {
    /// Re-request the current document, bypassing the HTTP cache.
    Reload,
    /// Load the configured shell URL afresh.
    LoadShell,
    /// There is no shell URL recorded to return to: refuse the reload.
    Nothing,
}

fn reload_action(current_uri: Option<&str>, have_shell_uri: bool) -> ReloadAction {
    match current_uri {
        Some(uri) if viewport_ipc::js::shell_url_allowed(uri) => ReloadAction::Reload,
        _ if have_shell_uri => ReloadAction::LoadShell,
        _ => ReloadAction::Nothing,
    }
}

/// A WebKit web view rendering into our WPE display.
pub struct WebView {
    view: *mut c_void,
    manager: *mut c_void,
    /// The shell URL this view was last told to load (`WebView::load`), as a C
    /// string ready to hand back to WebKit. [`WebView::reload`] returns to it
    /// when the document on screen is not one on the allowed shell origin.
    shell_uri: std::cell::RefCell<Option<CString>>,
    /// The GObject signal handlers connected on `manager` and `view`, as
    /// returned by `g_signal_connect_data`.
    ///
    /// Each handler's data is a Rust `Box` owned by the signal connection
    /// through a destroy notifier (`drop_message_context` /
    /// `drop_crash_sink`). Disconnecting both in [`Drop`] frees that data and
    /// leaves nothing for WebKit to emit into if it still holds a reference to
    /// either object.
    script_handler: u64,
    terminated_handler: u64,
    // The display must outlive the view.
    //
    // `Rc` and not `Arc`: `Display` wraps a raw WPE pointer and is neither
    // `Send` nor `Sync`, and everything that touches it runs on the thread
    // holding the GLib main context. An `Arc` would only pay for atomics it
    // cannot make sound anyway.
    _display: std::rc::Rc<Display>,
}

impl WebView {
    /// Connect the display and create a view on it.
    ///
    /// `console` mirrors the page's console into stdout. A shell that throws
    /// during startup otherwise renders nothing and says nothing, and the
    /// compositor just shows an empty desktop.
    pub fn new(
        display: std::rc::Rc<Display>,
        sink: Box<dyn MessageSink>,
        crash: Box<dyn CrashSink>,
        console: bool,
    ) -> Result<Self> {
        // SAFETY: the display handle is valid for the lifetime of `display`,
        // which this holds.
        let mut error: *mut GError = std::ptr::null_mut();
        let connected = unsafe { wpe_display_connect(display.handle(), &mut error) };
        if connected == 0 {
            // SAFETY: the error is ours if the call failed, and is freed here.
            let message = unsafe { take_error(error, "wpe_display_connect failed") };
            return Err(anyhow!(message));
        }

        let messages = Box::new(MessageContext {
            // Double-boxed so the trait object is one thin pointer that
            // survives being cast through `void *`.
            sink: Box::new(sink),
            view: std::ptr::null_mut(),
        });
        // Kept as a Box until the signal that owns it is connected, so the
        // early error paths below simply drop it.
        let crash = Box::new(crash);

        // SAFETY: every call below is a plain GObject function on objects
        // this owns, with arguments that outlive the call.
        unsafe {
            let manager = webkit_user_content_manager_new();
            if manager.is_null() {
                return Err(anyhow!("webkit_user_content_manager_new returned NULL"));
            }

            // The name the shell reaches for:
            // window.webkit.messageHandlers.viewport.postMessage(...)
            let name = CString::new("viewport").unwrap();
            if webkit_user_content_manager_register_script_message_handler(
                manager,
                name.as_ptr(),
                std::ptr::null(),
            ) == 0
            {
                g_object_unref(manager);
                return Err(anyhow!("could not register the script message handler"));
            }

            // The native handler exists in subframes as well, and the signal
            // that delivers its messages says nothing about which frame sent
            // one. This replaces the handler in every subframe before that
            // frame's own scripts run. It is the same guard the GTK shell
            // installs with webkit6's `UserScript`.
            let guard_source = CString::new(viewport_ipc::js::SUBFRAME_GUARD)
                .expect("the guard script contains no nul byte");
            let guard = webkit_user_script_new(
                guard_source.as_ptr(),
                WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES,
                WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START,
                std::ptr::null(),
                std::ptr::null(),
            );
            // Fail closed. This guard is the only control that keeps subframes
            // out of the bridge: the message handler's URI check below reads
            // the *main* frame's URI, and the signal does not say which frame
            // posted, so without the guard a remote subframe embedded in an
            // allowed shell page would be accepted as the shell itself. The
            // URI policy does not replace it — running without it is a hole,
            // not a fallback.
            if guard.is_null() {
                g_object_unref(manager);
                return Err(anyhow!(
                    "could not build the subframe bridge guard; refusing to run without it"
                ));
            }
            webkit_user_content_manager_add_script(manager, guard);
            // The manager holds its own reference; this is the reference
            // `webkit_user_script_new` handed over.
            webkit_user_script_unref(guard);

            // Detailed signal: only messages for our handler name.
            //
            // The handler data is a `Box` whose ownership passes to the signal
            // connection: `drop_message_context` is its destroy notifier, so
            // it is freed exactly once when the handler is disconnected (in
            // `WebView::drop`) or the manager is finalised. Keeping it as a
            // `Box` in `WebView` would leave a Rust reference aliasing the raw
            // pointer C holds, and leaving the handler connected past this
            // struct would let WebKit emit into freed memory.
            let signal = CString::new("script-message-received::viewport").unwrap();
            let messages = Box::into_raw(messages);
            // `GCallback` erases the concrete function signature at this API
            // boundary. GLib's marshaller for this signal calls the handler
            // with `(manager, JSCValue, user_data)`, exactly the concrete ABI
            // of `on_script_message`; it never calls the erased no-arg type.
            let script_handler = g_signal_connect_data(
                manager,
                signal.as_ptr(),
                Some(std::mem::transmute::<
                    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void),
                    unsafe extern "C" fn(),
                >(on_script_message)),
                messages.cast(),
                Some(drop_message_context),
                0,
            );

            // Constructed with properties rather than g_object_new's varargs.
            let display_property = CString::new("display").unwrap();
            let manager_property = CString::new("user-content-manager").unwrap();

            let mut display_value = GValue::zeroed();
            let mut manager_value = GValue::zeroed();
            g_value_init(&mut display_value, g_object_get_type());
            g_value_init(&mut manager_value, g_object_get_type());
            g_value_set_object(&mut display_value, display.handle());
            g_value_set_object(&mut manager_value, manager);

            let names = [display_property.as_ptr(), manager_property.as_ptr()];
            let values = [display_value, manager_value];
            let view = g_object_new_with_properties(
                webkit_web_view_get_type(),
                2,
                names.as_ptr(),
                values.as_ptr(),
            );

            g_value_unset(&mut display_value);
            g_value_unset(&mut manager_value);

            if view.is_null() {
                // The manager's unref finalises it (nothing else holds a
                // reference yet), which disconnects the signal and runs the
                // destroy notifier that frees `messages`.
                g_object_unref(manager);
                return Err(anyhow!("the web view could not be created"));
            }

            // The signal handler is connected already, but cannot fire until
            // the page exists; point it at the view before that is possible.
            // Writing through the raw pointer the signal owns leaves no Rust
            // reference aliasing it.
            (*messages).view = view;

            // Connected on the view rather than the content manager, because
            // this is the view's signal — and only once the view exists, which
            // is why it is here and not up with the message handler.
            //
            // As with the message handler, the signal connection owns the
            // `Box<Box<dyn CrashSink>>` through its destroy notifier.
            let terminated = CString::new("web-process-terminated").unwrap();
            let crash = Box::into_raw(crash);
            // The same `GCallback` erasure is sound here: this signal's
            // marshaller supplies `(view, reason, user_data)`, where `reason`
            // is WebKit's 32-bit C enum, matching the concrete callback ABI.
            let terminated_handler = g_signal_connect_data(
                view,
                terminated.as_ptr(),
                Some(std::mem::transmute::<
                    unsafe extern "C" fn(*mut c_void, u32, *mut c_void),
                    unsafe extern "C" fn(),
                >(on_web_process_terminated)),
                crash.cast(),
                Some(drop_crash_sink),
                0,
            );

            if console {
                let settings = webkit_web_view_get_settings(view);
                if !settings.is_null() {
                    webkit_settings_set_enable_write_console_messages_to_stdout(settings, 1);
                }
            }

            Ok(Self {
                view,
                manager,
                shell_uri: std::cell::RefCell::new(None),
                script_handler,
                terminated_handler,
                _display: display,
            })
        }
    }

    /// Load a URL, replacing whatever is showing.
    ///
    /// The origin policy is enforced here as well as in the compositor's URL
    /// resolution, because this is the in-process engine: a page loaded past
    /// the policy is a page whose messages could run commands.
    ///
    /// The URL is remembered as the view's shell URL: [`WebView::reload`]
    /// returns to it when the page has left the allowed origin.
    pub fn load(&self, uri: &str) -> Result<()> {
        anyhow::ensure!(
            viewport_ipc::js::shell_url_allowed(uri),
            "refusing to load a non-loopback shell from {uri}; set {}=1 to allow a remote origin",
            viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
        );
        let uri = CString::new(uri).map_err(|_| anyhow!("the URL contains a nul byte"))?;
        // SAFETY: `view` is valid and the string outlives the call.
        unsafe { webkit_web_view_load_uri(self.view, uri.as_ptr()) };
        *self.shell_uri.borrow_mut() = Some(uri);
        Ok(())
    }

    /// Load a file path as a `file://` URL.
    pub fn load_file(&self, path: &Path) -> Result<()> {
        self.load(&crate::file_url(path))
    }

    /// Deliver a message to the page.
    ///
    /// Becomes the same `CustomEvent` the C build dispatches, so the shell's
    /// existing listener needs no change.
    pub fn post(&self, json: &str) -> Result<()> {
        self.evaluate(&viewport_ipc::js::dispatch(json))
    }

    /// Whether events may be evaluated into the document currently showing.
    ///
    /// `None` is the moment before the first load; the URL that load was given
    /// already passed the policy, so events waiting for the page are fine.
    /// Once a document exists it has to pass the same policy: a page that
    /// navigated or redirected to a remote origin must not be handed the
    /// desktop's clipboard, notifications or session state.
    fn current_origin_allowed(&self) -> bool {
        match self.uri() {
            Some(uri) => viewport_ipc::js::shell_url_allowed(&uri),
            None => true,
        }
    }

    /// Run a script in the page.
    pub fn evaluate(&self, script: &str) -> Result<()> {
        if !self.current_origin_allowed() {
            return Err(anyhow!(
                "the current page is not a file:/loopback shell origin; event dropped"
            ));
        }
        let script = CString::new(script).map_err(|_| anyhow!("the script contains a nul byte"))?;
        // SAFETY: -1 means "nul-terminated"; the remaining pointers are
        // optional and null here, and no callback is registered because
        // nothing needs the result.
        unsafe {
            webkit_web_view_evaluate_javascript(
                self.view,
                script.as_ptr(),
                -1,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
            );
        }
        Ok(())
    }

    /// What the view is showing, if anything.
    ///
    /// Needed after a crash: reloading is not enough on its own, because a web
    /// process that died mid-load leaves the view with nothing to reload.
    pub fn uri(&self) -> Option<String> {
        // SAFETY: `view` is valid. The string is WebKit's and stays valid
        // until the view navigates, which cannot happen across this copy.
        unsafe {
            let uri = webkit_web_view_get_uri(self.view);
            if uri.is_null() {
                return None;
            }
            Some(CStr::from_ptr(uri).to_string_lossy().into_owned())
        }
    }

    /// Reload, ignoring the HTTP cache. The escape hatch for a shell being
    /// edited live.
    ///
    /// Only a document on the allowed shell origin is reloaded in place. A
    /// page that left the origin — a remote redirect, WebKit's own error page
    /// — or a view with nothing loaded is not something a reload brings back,
    /// so recovery is a fresh load of the shell URL this view was last told to
    /// load (`load` answered the origin policy for it). Refusing outright, as
    /// this used to, stranded the shell on the wrong document until the
    /// compositor restarted it. See [`reload_action`].
    pub fn reload(&self) {
        let have_shell_uri = self.shell_uri.borrow().is_some();
        match reload_action(self.uri().as_deref(), have_shell_uri) {
            ReloadAction::Reload => {
                // SAFETY: `view` is valid.
                unsafe { webkit_web_view_reload_bypass_cache(self.view) };
            }
            ReloadAction::LoadShell => {
                tracing::info!(
                    "reloading the shell URL afresh: the page left the allowed shell origin"
                );
                // The borrow is held across the call so the C string stays
                // alive for as long as WebKit may read it synchronously.
                let shell_uri = self.shell_uri.borrow();
                if let Some(uri) = shell_uri.as_ref() {
                    // SAFETY: `view` is valid, and the stored string outlives
                    // the call.
                    unsafe { webkit_web_view_load_uri(self.view, uri.as_ptr()) };
                }
            }
            ReloadAction::Nothing => {
                tracing::warn!(
                    "refusing to reload a page that left the allowed shell origin: \
                     no shell URL was ever loaded into this view"
                );
            }
        }
    }

    /// Give a frame's buffer back to WebKit's pool.
    ///
    /// Distinct from acknowledging it, which the shim's `frame_done` does:
    /// acknowledging says the frame reached the screen and lets the frame
    /// clock schedule the next paint, this says nothing samples the memory
    /// any more. A compositor that only ever acknowledges never returns a
    /// buffer, so the pool drains and WebKit stops painting — with the last
    /// frame still on screen, which reads as a frozen display rather than a
    /// stalled engine.
    ///
    /// Goes through `webkit_web_view_get_wpe_view` rather than the shim
    /// because the shim is only there for the GObject subclassing that cannot
    /// be done safely from Rust, and this is a plain call.
    pub fn frame_release(&self, token: &crate::wpe::FrameToken) {
        // SAFETY: `view` is valid, and the buffer came from this view's own
        // render_buffer. Both calls are on the thread that drives GLib.
        unsafe {
            let wpe_view = webkit_web_view_get_wpe_view(self.view);
            if wpe_view.is_null() {
                // Nothing would ever get its buffers back, so say so rather
                // than silently stalling the engine one frame later.
                tracing::error!("the web view has no WPEView to release against");
                return;
            }
            wpe_view_buffer_released(wpe_view, token.as_ptr());
        }
    }
}

impl Drop for WebView {
    fn drop(&mut self) {
        // SAFETY: both handlers were connected in `new` on objects this still
        // holds a reference to, and are disconnected once. Disconnecting runs
        // the signal's destroy notifier, freeing the Rust state behind it, so
        // nothing can be emitted into it afterwards. The unrefs release the
        // references taken at construction.
        unsafe {
            if self.script_handler != 0 {
                g_signal_handler_disconnect(self.manager, self.script_handler);
            }
            if self.terminated_handler != 0 {
                g_signal_handler_disconnect(self.view, self.terminated_handler);
            }
            g_object_unref(self.view);
            g_object_unref(self.manager);
        }
    }
}

impl std::fmt::Debug for WebView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebView").finish_non_exhaustive()
    }
}

/// The current main-frame URI, copied before WebKit can navigate again.
unsafe fn current_main_uri(view: *mut c_void) -> Option<String> {
    let uri = webkit_web_view_get_uri(view);
    if uri.is_null() {
        return None;
    }
    Some(CStr::from_ptr(uri).to_string_lossy().into_owned())
}

/// Frees the `MessageContext` owned by a script-message signal connection.
///
/// Passed as `g_signal_connect_data`'s destroy notifier: GLib runs it when the
/// handler is disconnected — in [`WebView::drop`], or when its manager is
/// finalised — so the box stays alive for every possible emission and is freed
/// exactly once.
unsafe extern "C" fn drop_message_context(data: *mut c_void, _closure: *mut c_void) {
    if !data.is_null() {
        drop(Box::from_raw(data as *mut MessageContext));
    }
}

/// Frees the `CrashSink` owned by a `web-process-terminated` connection.
///
/// The counterpart of [`drop_message_context`] for the crash signal's
/// double-boxed trait object.
unsafe extern "C" fn drop_crash_sink(data: *mut c_void, _closure: *mut c_void) {
    if !data.is_null() {
        drop(Box::from_raw(data as *mut Box<dyn CrashSink>));
    }
}

/// The `script-message-received` handler.
///
/// WebKit does not say which frame sent the message, so the subframe guard
/// script and this origin check are the two available controls: the view's URI
/// is the main frame's, re-read for every message, so navigating away from an
/// allowed origin revokes the bridge immediately.
unsafe extern "C" fn on_script_message(
    _manager: *mut c_void,
    value: *mut c_void,
    user: *mut c_void,
) {
    if user.is_null() || value.is_null() {
        return;
    }

    // A panic must not unwind into C.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The signal connection owns this box; access it through the raw
        // pointer GLib handed back rather than materialising a Rust reference
        // to it (no `Box` in `WebView` aliases it any more).
        let messages = user.cast::<MessageContext>();
        if (*messages).view.is_null() {
            return;
        }
        let allowed = current_main_uri((*messages).view)
            .as_deref()
            .map(viewport_ipc::js::shell_url_allowed)
            .unwrap_or(false);
        if !allowed {
            if !DROP_WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "dropping a page-to-compositor message: the main frame's URI is not \
                     a file:/loopback origin, or the document has gone away; set {}=1 \
                     to allow a remote shell",
                    viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
                );
            }
            return;
        }

        // Accept either a JSON string or a live object, so page authors can
        // call postMessage({...}) without stringifying by hand — same as the
        // C build. Both conversions return a newly allocated, nul-terminated
        // string (or null): `CStr` only borrows it until the `g_free` below.
        let text = if jsc_value_is_string(value) != 0 {
            jsc_value_to_string(value)
        } else {
            jsc_value_to_json(value, 0)
        };
        if text.is_null() {
            return;
        }

        if let Ok(json) = CStr::from_ptr(text).to_str() {
            (*messages).sink.message(json);
        }
        g_free(text as *mut c_void);
    }));
}

/// The `web-process-terminated` handler.
unsafe extern "C" fn on_web_process_terminated(_view: *mut c_void, reason: u32, user: *mut c_void) {
    if user.is_null() {
        return;
    }

    // A panic must not unwind into C — and this one runs while WebKit is
    // already handling a death, which is the worst place to add a second.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The signal connection owns this box; access it through the raw
        // pointer GLib handed back rather than materialising a Rust reference.
        let sink = user.cast::<Box<dyn CrashSink>>();
        (*sink).terminated(Termination::from_raw(reason));
    }));
}

/// Take a `GError`'s message and free it.
unsafe fn take_error(error: *mut GError, fallback: &str) -> String {
    if error.is_null() {
        return fallback.to_owned();
    }
    let message = if (*error).message.is_null() {
        fallback.to_owned()
    } else {
        CStr::from_ptr((*error).message)
            .to_string_lossy()
            .into_owned()
    };
    g_error_free(error);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `WebKitWebProcessTerminationReason` is a C enum whose values are part
    /// of WebKit's ABI. An unknown future variant has to be treated as a
    /// crash — refusing to act on it would leave a dead page on screen — and
    /// only the API termination is something not to recover from.
    #[test]
    fn termination_reasons_map_to_the_recoveries_they_earn() {
        assert_eq!(Termination::from_raw(0), Termination::Crashed);
        assert_eq!(Termination::from_raw(1), Termination::ExceededMemoryLimit);
        assert_eq!(Termination::from_raw(2), Termination::TerminatedByApi);
        // A value this build cannot name is still a death to recover from.
        assert_eq!(Termination::from_raw(99), Termination::Crashed);

        assert!(Termination::Crashed.is_recoverable());
        assert!(Termination::ExceededMemoryLimit.is_recoverable());
        assert!(
            !Termination::TerminatedByApi.is_recoverable(),
            "an API termination is the engine shutting down, not a crash"
        );

        assert_eq!(Termination::Crashed.to_string(), "the web process crashed");
        assert_eq!(
            Termination::ExceededMemoryLimit.to_string(),
            "the web process exceeded its memory limit"
        );
        assert_eq!(
            Termination::TerminatedByApi.to_string(),
            "the web process was terminated by an API call"
        );
    }

    /// A reload of a document that is not on the allowed shell origin is not a
    /// reload at all.
    ///
    /// The origin gate used to refuse it outright, which left a shell that
    /// navigated to a remote page (or came up on WebKit's own error page)
    /// stuck there for good: `shell.reload` did nothing and only restarting
    /// the compositor's shell slot recovered the desktop. The recovery is the
    /// shell URL the view was last told to load — which already passed the
    /// origin policy in `load` — and a view that was never given one still
    /// refuses rather than loading anything off-origin.
    #[test]
    fn a_reload_off_the_allowed_origin_loads_the_shell_url_afresh() {
        // On-origin: an ordinary cache-bypassing reload.
        assert_eq!(
            reload_action(Some("file:///usr/share/viewport/shell/index.html"), true),
            ReloadAction::Reload
        );
        assert_eq!(
            reload_action(Some("http://127.0.0.1:8080/"), true),
            ReloadAction::Reload
        );
        // Left the allowed origin: back to the configured shell URL.
        assert_eq!(
            reload_action(Some("https://example.com/"), true),
            ReloadAction::LoadShell,
            "a page that left the shell origin must not be reloaded in place"
        );
        // WebKit's own error page — about:blank or any other refused URI.
        assert_eq!(
            reload_action(Some("about:blank"), true),
            ReloadAction::LoadShell
        );
        // Nothing loaded at all: a reload has nothing to re-request.
        assert_eq!(reload_action(None, true), ReloadAction::LoadShell);
        // Nothing to return to: refuse, and never load the off-origin page.
        assert_eq!(
            reload_action(Some("https://example.com/"), false),
            ReloadAction::Nothing
        );
        assert_eq!(reload_action(None, false), ReloadAction::Nothing);
    }

    /// A failed WPE call that could not set a `GError` reports the fallback
    /// message rather than dereferencing a null pointer.
    #[test]
    fn a_missing_gerror_is_the_fallback_message() {
        // SAFETY: a null pointer is exactly what the function checks for, and
        // nothing is freed for it.
        assert_eq!(
            unsafe { take_error(std::ptr::null_mut(), "wpe_display_connect failed") },
            "wpe_display_connect failed"
        );
    }

    struct DropCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl MessageSink for DropCounter {
        fn message(&mut self, _json: &str) {}
    }

    impl CrashSink for DropCounter {
        fn terminated(&mut self, _reason: Termination) {}
    }

    /// The signal destroy notifiers free the boxed handler state exactly once
    /// — the state stays alive for every emission and is not leaked — and
    /// tolerate the null data pointer GLib may pass.
    #[test]
    fn the_signal_destroy_notifiers_free_their_handler_state() {
        let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let context = Box::into_raw(Box::new(MessageContext {
            sink: Box::new(Box::new(DropCounter(drops.clone()))),
            view: std::ptr::null_mut(),
        }));
        // SAFETY: `context` came from `Box::into_raw` above and has not been
        // freed; the second argument is the unused GClosure.
        unsafe { drop_message_context(context.cast(), std::ptr::null_mut()) };
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        let crash = Box::into_raw(Box::new(
            Box::new(DropCounter(drops.clone())) as Box<dyn CrashSink>
        ));
        // SAFETY: `crash` came from `Box::into_raw` above and has not been
        // freed.
        unsafe { drop_crash_sink(crash.cast(), std::ptr::null_mut()) };
        assert_eq!(drops.load(Ordering::SeqCst), 2);

        // SAFETY: the notifiers check for a null data pointer first.
        unsafe {
            drop_message_context(std::ptr::null_mut(), std::ptr::null_mut());
            drop_crash_sink(std::ptr::null_mut(), std::ptr::null_mut());
        }
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }
}
