// SPDX-License-Identifier: GPL-3.0-or-later
//
// Compositor state. Ports src/server.c.

use std::ffi::OsString;
use std::sync::Arc;

use smithay::backend::renderer::{Bind, ExportMem, Offscreen, Renderer};
use smithay::desktop::{PopupManager, Space, Window, WindowSurfaceType};
use smithay::input::{Seat, SeatState};
use smithay::output::Output;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction};
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1;
use smithay::reexports::wayland_server::backend::{
    ClientData, ClientId, DisconnectReason, GlobalId, ObjectId,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle, Resource as _};
use smithay::utils::{Logical, Physical, Point, Rectangle};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::socket::ListeningSocketSource;

use viewport_ipc::event::{Config, OutputInfo};
use viewport_ipc::{Event, Transform};

use smithay::xwayland::X11Wm;

use crate::ipc::Ipc;
use crate::shell_pacing::ShellPacing;
use crate::views::{Views, NO_VIEW};

mod auto_hdr;
mod capture;
mod clipboard_launcher;
mod config_apply;
mod frame_barriers;
mod frame_clock;
mod ghost;
mod lock_power;
mod output_controls;
mod outputs;
mod render_frame;
mod screencast;
mod shell_lifecycle;

pub(crate) use capture::capture_expected_size;
pub(crate) use config_apply::input_event_map;
pub(crate) use frame_barriers::live_surfaces;
pub(crate) use lock_power::lock_frame_has_landed;
pub(crate) use outputs::{install_output_global, remove_output_global, IccBakeResult, IccLoaded};
pub use shell_lifecycle::ClientState;

/// Where an asset shipped with the compositor lives.
///
/// Beside the binary first — `<prefix>/bin/viewport` means
/// `<prefix>/share/viewport/…` — because an installed compositor is started
/// from wherever the user happened to be standing, and a path relative to the
/// working directory then finds nothing. The source tree is the fallback, for
/// a build run out of it.
///
/// Getting this wrong is a session with no shell at all: grey where the
/// wallpaper and the bar should be, and a load error naming a file in whatever
/// directory the login shell started in.
// Only the web engine's paths use this; dead, honestly, without it.
#[cfg_attr(not(feature = "wpe"), allow(dead_code))]
pub fn shipped_asset(relative: &str) -> String {
    if let Ok(exe) = std::env::current_exe() {
        // One more parent than looks right: a wrapped binary is
        // `<prefix>/bin/.viewport-wrapped`, and both forms want `<prefix>`.
        if let Some(prefix) = exe.parent().and_then(|bin| bin.parent()) {
            let installed = prefix.join("share/viewport").join(relative);
            if installed.exists() {
                return format!("file://{}", installed.display());
            }
        }
    }
    let here = std::env::current_dir().unwrap_or_default();
    format!("file://{}/data/{relative}", here.display())
}

/// An offscreen kept between captures, and what shape it is.
///
/// Boxed as `Any` in the state: what a renderer composites into is its own
/// type, and the capture paths are generic over it.
struct CaptureScratch<B> {
    format: smithay::backend::allocator::Fourcc,
    size: smithay::utils::Size<i32, smithay::utils::Buffer>,
    buffer: B,
}

/// How many capture buffers are held between frames.
///
/// One per thing being captured at once — a monitor, the desk, a window or two
/// — and past that the oldest goes, rather than a screen's worth of memory
/// being held for a shape nothing asks for any more.
const KEPT_CAPTURE_TARGETS: usize = 4;

/// How many shell overlay rectangles one message may carry.
///
/// Generous far past what a desktop draws — notifications, a chooser, an
/// overview's worth — and finite because the list arrives over the control
/// socket and is walked on every frame; see `set_shell_overlays`.
const MAX_SHELL_OVERLAYS: usize = 4096;

/// How long a monitor change stands before it is undone unconditionally.
///
/// Twelve seconds, which is what `docs/ipc.md` has promised since before
/// anything armed the deadline. Long enough to find the button on a screen
/// that came back looking wrong, short enough that a screen that did not come
/// back at all is not a session somebody has to reboot out of. See
/// [`ViewportState::arm_output_revert`].
pub const OUTPUT_REVERT_AFTER: std::time::Duration = std::time::Duration::from_secs(12);

/// How long tests wait for the revert deadline, from `VIEWPORT_OUTPUT_REVERT_SECS`.
///
/// Production stays at the documented twelve seconds. Integration tests
/// published by `scripts/integration.sh` set this to a fraction of a second
/// so the expiry case does not take twelve seconds of suite time — and,
/// more importantly, does not depend on a wall-clock race with the shell's
/// own 13 s UI mirror. Only honoured when the value parses as a number in
/// `(0, 12)`: a stray environment variable on a developer's session must
/// never shorten the real confirmation window.
pub(crate) fn output_revert_after() -> std::time::Duration {
    match std::env::var("VIEWPORT_OUTPUT_REVERT_SECS") {
        Ok(text) => text
            .parse::<f64>()
            .ok()
            .filter(|secs| *secs > 0.0 && *secs < OUTPUT_REVERT_AFTER.as_secs_f64())
            .map(std::time::Duration::from_secs_f64)
            .unwrap_or(OUTPUT_REVERT_AFTER),
        Err(_) => OUTPUT_REVERT_AFTER,
    }
}

/// Take back a capture buffer of this exact shape, if one is held.
fn take_scratch<B: 'static>(
    held: &mut Vec<Box<dyn std::any::Any>>,
    format: smithay::backend::allocator::Fourcc,
    size: smithay::utils::Size<i32, smithay::utils::Buffer>,
) -> Option<B> {
    let at = held.iter().position(|entry| {
        entry
            .downcast_ref::<CaptureScratch<B>>()
            .is_some_and(|scratch| scratch.format == format && scratch.size == size)
    })?;
    // Cannot fail: the position was found by downcasting to this very type.
    let scratch = held.remove(at).downcast::<CaptureScratch<B>>().ok()?;
    Some(scratch.buffer)
}

/// Hold a capture buffer for the next capture of the same shape.
fn keep_scratch<B: 'static>(
    held: &mut Vec<Box<dyn std::any::Any>>,
    format: smithay::backend::allocator::Fourcc,
    size: smithay::utils::Size<i32, smithay::utils::Buffer>,
    buffer: B,
) {
    held.push(Box::new(CaptureScratch {
        format,
        size,
        buffer,
    }));
    while held.len() > KEPT_CAPTURE_TARGETS {
        // Order does not matter: this is a pool of reusable buffers, not an
        // ordered queue. swap_remove is O(1) where remove(0) shifts every
        // remaining element.
        held.swap_remove(0);
    }
}

/// A screenshot a client asked for and has not been given yet.
#[derive(Clone)]
pub struct PendingCopy {
    pub frame: smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    pub buffer: smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    pub output: Output,
    pub region: Rectangle<i32, smithay::utils::Physical>,
    pub overlay_cursor: bool,
    /// Whether the client used `copy_with_damage`, and so expects a damage
    /// event before `ready`.
    pub with_damage: bool,
    /// When the copy was queued, so the housekeeping tick can expire it
    /// (see `crate::screenshot::SCREENSHOT_TIMEOUT`). Without it a copy held
    /// behind a fence that never signals waited on no pass and pinned its
    /// buffer for the rest of the session.
    pub queued_at: std::time::Instant,
}

/// What an `ext-image-copy-capture` frame is waiting on, and since when.
///
/// Carried beside the `Frame` itself — the protocol object cannot grow a
/// field of its own — so the housekeeping tick can expire a frame held
/// behind a fence that never signals, exactly as it expires a
/// [`PendingCopy`] (see `queued_at` there and
/// `crate::screenshot::SCREENSHOT_TIMEOUT`). `queued_at` is when the frame
/// was queued; `expected_size` is the source size the session's buffer
/// constraints negotiated at queue time, for the serve-time mode check
/// (`ViewportState::capture_expected_size`).
pub struct PendingCaptureFrame {
    pub target: CaptureTarget,
    pub frame: smithay::wayland::image_copy_capture::Frame,
    pub queued_at: std::time::Instant,
    pub expected_size: Option<smithay::utils::Size<i32, smithay::utils::Physical>>,
    /// The client whose session asked for this frame.
    ///
    /// The pending queue is bounded per client as well as in total, and this
    /// is what tells one client's frames from another's. A client holds one
    /// outstanding frame per session — Smithay refuses a second `create_frame`
    /// before the last frame is destroyed — but it can create sessions freely,
    /// so without this a single client could take every slot and leave a
    /// recorder behind it refused. `None` once the client has disconnected,
    /// which is counted against the total only: the tick reaps those frames
    /// rather than the queue reserving a share for a client that is gone.
    pub client: Option<smithay::reexports::wayland_server::backend::ClientId>,
}

/// What starting a share put in motion, and what its answer is made of.
///
/// The stream itself is already in `casts`; this carries everything else the
/// portal reply needs, which cannot be read back later — most of it because
/// it described the source before the source was taken, and the node because
/// it does not exist yet at all. See [`ViewportState::start_cast`].
struct BegunCast {
    /// Where the naming stands, and who to tell when it moves.
    arrival: crate::screencast::stream::Arrival,
    /// Which stream in `casts` this is, for taking it back out if the node
    /// never arrives: until then every stream answers the same placeholder
    /// node number, and the wrong teardown would take somebody else's share.
    stream_id: u64,
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
    /// What it is called, for the log line and for saying what was lost.
    name: String,
}

/// A share begun and not yet answered: the stream exists, but PipeWire has
/// not named its node yet, so the portal reply that carries the number is
/// still owed.
///
/// Everything the *success* needs travels with the promise instead, because
/// that is where the success leaves from; what waits here is exactly what a
/// failure needs, since giving up is done from the compositor's timer and
/// that is the only place allowed to tear a half-made stream back out. See
/// [`ViewportState::finish_share`].
struct PendingShare {
    /// Which deadline this is. Rising per share, like the chooser's id, so a
    /// timer firing late cannot settle somebody else's share.
    id: u64,
    arrival: crate::screencast::stream::Arrival,
    stream_id: u64,
    name: String,
    reply: crate::screencast::Reply,
}

/// Where a monitor was and how it was turned, so that unplugging it is not the
/// same as never having configured it.
///
/// The mode is here too: a connector coming back is re-scanned from scratch and
/// takes the config file's mode or the panel's preferred one, so a rate chosen
/// through `output.configure` was lost with everything else.
#[derive(Debug, Clone, PartialEq)]
pub struct RememberedOutput {
    pub x: i32,
    pub y: i32,
    pub transform: smithay::utils::Transform,
    pub scale: f64,
    pub mode: Option<smithay::output::Mode>,
}

/// Whether a configure request named a position at all.
///
/// A request naming neither axis is about a mode, a scale, a rotation or the
/// power, and must not write the live rectangle down as the arrangement — see
/// `ViewportState::remember_output_shape`.
pub(crate) fn names_a_position(x: Option<i32>, y: Option<i32>) -> bool {
    x.is_some() || y.is_some()
}

/// Where the keyboard is, as the pointer-capture policy needs it.
///
/// See `ViewportState::keyboard_holder`: the difference between `Nothing` and
/// `Elsewhere` is the whole point, because a capture is ended for the one and
/// kept for the other.
enum KeyboardHolder {
    /// No keyboard focus at all.
    Nothing,
    /// A window, named by its view.
    View(u32),
    /// A surface that stands for no window: the shell's page, a layer
    /// surface, the lock screen.
    Elsewhere,
}

pub struct ViewportState {
    pub start_time: std::time::Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, Self>,
    pub loop_signal: LoopSignal,

    pub space: Space<Window>,
    pub popups: PopupManager,

    /// The window registry. Separate from `space` on purpose — see
    /// [`crate::views`].
    pub views: Views,
    pub focused: u32,

    pub ipc: Ipc,
    pub shell_announced: bool,

    /// What the shell is told on connect, and what the config file patches.
    /// The built-in values are C's (`src/main.c:61`).
    pub config: Config,
    /// The bar's whole-override list in the file's own shape, next to the
    /// shell's copy above.
    ///
    /// The runtime setters reach the bar through `apply_bar_config`, which
    /// prices the samplers off the file shapes; keeping the override's
    /// own shape is what lets a `config.bar_widgets` change leave the
    /// override standing — which is the file's precedence — instead of
    /// converting the shell's copy back. Set by every apply.
    pub bar_items_config: Option<Vec<crate::config::BarItemConfig>>,
    /// Compiled compositor-side policy for layer-shell namespaces.
    pub layer_rules: crate::layer::Rules,
    /// Where the shell is loaded from, when the config names somewhere.
    pub shell_url: Option<String>,
    /// The config file's `outputs` block, kept because an output named there
    /// may be plugged in later.
    pub output_config: std::collections::HashMap<String, crate::config::OutputConfig>,
    /// Per-device settings retained for devices hotplugged after config load.
    pub input_config: std::collections::HashMap<String, crate::config::InputConfig>,
    /// How each monitor was arranged when it was last seen, by connector name.
    ///
    /// A connector that comes back is a new output as far as the backend is
    /// concerned: it is placed to the right of everything else, in whatever
    /// order the connectors are enumerated, turned the way it left the factory.
    /// Two monitors switched off overnight therefore came back swapped, and a
    /// rotated one came back landscape. This is what they go back to.
    pub output_memory: std::collections::HashMap<String, RememberedOutput>,
    /// Physical mirror sinks keyed by sink connector, naming direct sources.
    pub output_mirrors: std::collections::HashMap<String, String>,
    /// The `wl_output` global each head owns, by output name — the only record
    /// of whether a head has one.
    ///
    /// One registry for both backends, rather than one map each. Each backend
    /// used to keep its own (the udev surface's `global` field, the headless
    /// `globals` map) and answer only for its own heads, so a question asked of
    /// one got half the state as its answer: `needs_global` in
    /// `set_output_enabled` read "the udev surface has no global *or* the
    /// headless map does not know this name", and the second half is true for
    /// every DRM head as soon as any virtual output exists. Re-enabling such a
    /// head therefore created a second global over the one its surface already
    /// held, and the creation overwrote the only reference to the first — which
    /// was then advertised for the rest of the session with nothing left that
    /// could withdraw it.
    ///
    /// Keyed by name because that is what both backends agree on and what every
    /// teardown path has in hand. Written only through
    /// [`install_output_global`], which destroys before it creates, and cleared
    /// only through [`remove_output_global`].
    pub output_globals: std::collections::HashMap<String, GlobalId>,
    /// Which outputs have had an `output.configure` applied since they appeared.
    ///
    /// The first request for a head is not a no-op however well it matches the
    /// live state: it is what tells the shell and output-management clients the
    /// head exists and starts its frame clock. `output_configure` uses this to
    /// tell that first run from a repeat, and `apply_output_config` uses it to
    /// decide whether a file entry that changes nothing may be skipped.
    /// Dropped when the output goes, so a monitor plugged back in is new again.
    pub output_configure_applied: std::collections::HashSet<String>,
    /// Explicit per-head VRR policies. Heads absent here use the legacy global
    /// `adaptive_sync` default.
    pub output_vrr: std::collections::HashMap<String, viewport_ipc::event::VrrMode>,
    /// Last state successfully requested from KMS, for publication and to
    /// avoid programming VRR on unrelated output frames.
    pub output_vrr_effective: std::collections::HashMap<String, bool>,
    pub output_vrr_wanted: std::collections::HashMap<String, bool>,
    /// What to run once the compositor is up.
    pub startup: Option<String>,
    /// Environment variables from the config file, for every child this
    /// session starts. Applied to this process at startup too, so the
    /// compositor sees them; kept here so a reload's value reaches the next
    /// program started even though the process environment cannot be changed
    /// safely once threads are running. See [`Self::child_display_env`].
    pub session_env: Vec<(String, String)>,
    /// The D-Bus notification service, forwarding to the shell.
    pub notifications: crate::notification::Notifications,
    /// What was notified, kept after the popup has gone.
    ///
    /// Here rather than in the shell because the shell is a page that
    /// restarts and reloads; see `crate::notification::History`.
    pub notification_history: crate::notification::History,
    /// The system tray, forwarded to the shell the same way.
    pub tray: crate::tray::Tray,
    /// What is playing, for the bar's media widget. Idle unless one is on it.
    pub mpris: crate::mpris::Mpris,
    /// AI subscription limits and OpenRouter credits. Idle unless an AI widget
    /// has a usable credential.
    pub ai_usage: crate::ai_usage::AiUsage,
    /// Battery, lid and power profiles. Idle unless a widget or lid policy
    /// wants it.
    pub power: crate::power::Power,
    /// The wireless radio, for the shell's network picker. Idle until one
    /// opens; the compositor has no use for it otherwise.
    pub network: crate::network::Network,
    /// The Bluetooth adapter, for the shell's Bluetooth picker. Idle on the
    /// same terms, and stops the radio scanning when the picker closes.
    pub bluetooth: crate::bluetooth::Bluetooth,
    /// What closing the lid does. Applied here rather than on the worker:
    /// lock and blank are compositor policy.
    pub lid: crate::power::LidAction,
    /// Last lid state the worker reported, so a repeat snapshot does not
    /// lock again.
    pub last_lid_closed: Option<bool>,
    /// The last few things copied, so a selection outlives the client that
    /// offered it.
    pub clipboard: crate::clipboard::Clipboard,
    /// The applications the last `launcher.query` answered with, in the order
    /// the `launcher.list` named them.
    ///
    /// Kept because `launcher.launch` names an index into that list rather
    /// than a name: an `id` from a list that is no longer on screen is refused
    /// rather than guessed at.
    pub launcher_list: Vec<crate::launcher::App>,
    /// The list `launcher_list` is, counted in queries.
    ///
    /// A `launcher.launch` carries the generation of the list its row came
    /// from, and one that names a generation the compositor has moved past is
    /// refused: the keystroke that asked for the list the row is in may still
    /// be on its way, and an `id` from the old list is almost always in range
    /// of the new one — the wrong application is worse than nothing.
    pub launcher_generation: u64,
    /// The launcher's scanner: the thread that walks the applications
    /// directories and resolves the icons, and the mailbox to reach it on.
    ///
    /// A query used to do both on this thread — a directory walk and up to a
    /// hundred icon reads per keystroke, with frames waiting behind them. Now
    /// the keystroke posts and the answer comes back through a calloop
    /// channel the way a notification does; see `crate::launcher::Scanner`,
    /// which keeps the icon cache on the thread that fills it. Absent where
    /// the thread would not start, and the query answered here as it always
    /// was.
    pub launcher_scan: crate::launcher::Scanner,
    /// The icon theme the launcher's icons are looked up in.
    ///
    /// The tray keeps its own copy for its worker thread; this one travels
    /// with each query the launcher's scanner is sent, so an answer is always
    /// drawn from the theme it was asked under. Both are set from the same
    /// key, in the same place.
    pub icon_theme: String,
    /// Whether the configuration wants a tray at all. Kept because the
    /// configuration is read before the event loop has anywhere to send one,
    /// and `Tray::attach` acts on it once it does.
    pub tray_enabled: bool,
    /// The settings portal, which is how a client learns the session is dark.
    pub appearance: crate::appearance::Appearance,
    /// System statistics for the bar, sampled here because the page cannot.
    pub status: crate::status::Status,
    /// Locking and blanking after a while, off unless the file asks.
    pub idle: crate::idle::Idle,
    pub idle_settings: crate::idle::Settings,
    /// The idle dim brightness multiplier currently on the gamma ramps (1.0 is
    /// no dim). Ramped down by `idle_tick` as the desk sits idle and reset to
    /// 1.0 by any input; applied through `apply_effective_gamma` so it composes
    /// with the calibration and any night-light client rather than replacing
    /// them.
    pub idle_dim: f64,
    /// Global shortcuts an application is allowed to hear, by session.
    ///
    /// Read on every key press that no binding claimed, which is why it is a
    /// flat list rather than a map: it is empty on a desktop where nothing has
    /// asked, and a handful of entries where something has.
    pub shortcuts: Vec<crate::shortcuts::Grant>,
    /// Which of those are held down right now, by the key that fired them, so
    /// the release can say which shortcut stopped.
    pub shortcuts_held: Vec<(u32, crate::shortcuts::Fired)>,
    /// Shortcuts that fired during the key filter, waiting to be announced.
    ///
    /// Queued rather than emitted where they are noticed: the filter runs
    /// inside the keyboard's own borrow of the seat, and a D-Bus write from
    /// there would be one more thing happening under a lock that the rest of
    /// the input path depends on.
    pub shortcuts_to_announce: Vec<(bool, crate::shortcuts::Fired)>,
    /// Whose request the chooser on screen is answering, when it is a
    /// shortcuts one. The session handle is not something the person has to
    /// read, so it travels here rather than on the `Picker` beside the chords
    /// and the application name, which are.
    pub pending_shortcuts: Option<(zbus::OwnedObjectPath, String)>,
    /// What was agreed to in earlier sessions.
    pub shortcuts_store: crate::shortcuts::Store,
    /// How the `Activated` and `Deactivated` signals get out.
    pub shortcut_signals: crate::shortcuts::Signals,
    /// The `org.freedesktop.ScreenSaver` connection, kept because dropping it
    /// takes the interface off the bus. Nothing else reads it.
    pub screensaver: Option<crate::dbus::sync::Connection>,
    /// Everything holding idle off from the session bus.
    ///
    /// Separate from `idle_inhibitors`, which is the Wayland protocol's list
    /// of surfaces, because these are not surfaces and do not die with one: a
    /// browser inhibiting over `org.freedesktop.ScreenSaver` has a connection
    /// and a cookie. Both lists answer the same question and
    /// `refresh_idle_inhibit` asks both. See `crate::inhibit`.
    pub bus_inhibitors: crate::inhibit::Registry,
    /// Whether Ctrl+Alt+F1..F12 may switch VT. A kiosk turns this off.
    pub vt_switching: bool,
    /// Whether clients are asked to let the compositor own the window frame.
    /// The shell draws one in DOM, so a client titlebar is a duplicate.
    pub server_decorations: bool,
    /// What the shell is told the system appearance is.
    pub dark_mode: bool,
    /// How many popups the last frame drew, so a change is said once rather
    /// than per frame.
    pub popups_drawn: std::collections::HashMap<String, usize>,
    /// The binding mode in force — sway's resize mode, or anything a config
    /// file invents. Empty is the ordinary keymap.
    pub binding_mode: String,
    /// Variable refresh, where the display does it.
    pub adaptive_sync: bool,
    /// Where to go if the shell will not load, and how long to wait for its
    /// first painted frame.
    pub fallback_url: Option<String>,
    pub load_timeout_ms: u64,
    /// The placement watchdog's arming: the windows the shell still owes a
    /// rectangle, and whether the deadline armed for them is the live one.
    /// See `crate::watchdog`.
    pub watchdog: crate::watchdog::Watchdog,
    /// Whether the logo key was down last time it was looked at, so the shell
    /// hears about a change rather than about every keystroke.
    pub logo_held: bool,

    /// While the overview is up the shell draws miniatures of every window and
    /// a click means "go there" rather than reaching the client underneath.
    pub overview: bool,
    pub active_output: Option<String>,

    /// The DRM backend, when running on real hardware rather than nested.
    pub udev: Option<crate::udev::Udev>,

    /// The virtual-output subsystem, when there is one.
    ///
    /// `Some` under `--headless` from startup, and on any other backend once
    /// `output.test_add` has plugged a virtual monitor into the running
    /// session — `headless::ensure_subsystem` brings it up lazily. Its frame
    /// timer drives only the virtual outputs, beside the real backend's own.
    pub headless: Option<crate::headless::Headless>,

    /// Keys whose press was intercepted, so the matching release can be too.
    pub suppressed_keys: Vec<smithay::input::keyboard::Keysym>,

    /// Bindings that fired without consuming their key.
    ///
    /// The keyboard filter runs with the keyboard borrowed and can only return
    /// one [`smithay::input::keyboard::FilterResult`], so a binding that must
    /// both run and let the key through cannot be carried out inside it. It is
    /// left here and run once the filter has returned, like an intercepted
    /// action but without the interception.
    pub deferred_bindings: Vec<crate::binding::Action>,

    /// The libinput device the last key or button event came from, by name.
    ///
    /// What a `device:` binding matches against. The seat's keyboard filter
    /// carries no device of its own — several physical keyboards feed one
    /// seat — so the input path records the name here as each event arrives
    /// and the binding matchers read it back. `None` until the first event,
    /// and for injected input, which has no physical device: a `device:`
    /// binding that names devices does not match it.
    pub current_input_device: Option<String>,

    /// Whether to prompt when a window stops responding (from
    /// `misc.enable_anr_dialog`). See `crate::anr`.
    pub anr_enabled: bool,
    /// Mapped xdg windows waiting on a pong, by view id, with the time the
    /// ping went out. A pong overdue past the deadline is flagged.
    pub anr_pending: std::collections::HashMap<u32, std::time::Instant>,
    /// Windows the shell has been told are not responding, by view id, with
    /// the time its dialog went up: unanswered past the grace it is resolved
    /// as "wait", and its pong clears it early. See `crate::anr`.
    pub anr_flagged: std::collections::HashMap<u32, std::time::Instant>,
    /// Per-window opacity fades (fadeDim) and popup arrival fades (fadePopups).
    pub fades: crate::fade::FadeTracker,
    /// This presented round's fade snapshot: the eased dim opacities and
    /// popup alphas `advance_fades` sampled once, read by every `frame_for`
    /// build in the round. Empty until the first presented round takes one —
    /// a capture built before any presentation reads targets, exactly as it
    /// did when the maps were built inside the builder only while active.
    pub fade_snapshot: crate::fade::FadeSnapshot,
    /// Per-compositor-instance input suppression, web-key, and scroll cache bookkeeping.
    pub(crate) input_bookkeeping: crate::input::InputBookkeeping,

    /// `long_press+` bindings waiting out their hold, by keysym.
    ///
    /// The action runs from the timer only while the key is still down; the
    /// release removes it, which is what makes a tap do nothing.
    pub long_press_pending: std::collections::HashMap<u32, crate::binding::Action>,

    /// `repeating+` bindings still held, by keysym. The timer reads this each
    /// time and stops when the release has taken the entry away.
    pub repeating_held: std::collections::HashMap<u32, crate::binding::Action>,

    /// The armed `long_press+` timer source for each key, by keysym.
    ///
    /// The hold tables above say whether an action is still wanted; these say
    /// which timer is still armed for it. A timer that is only in the loop —
    /// no token kept — cannot be taken out when the key comes up or goes down
    /// again, so it fires later against whatever the *next* hold put in the
    /// table: a rapid tap-then-hold runs its action half a second early, and
    /// a second `repeating+` hold stacks a second timer on the same key.
    pub long_press_timers:
        std::collections::HashMap<u32, smithay::reexports::calloop::RegistrationToken>,

    /// The armed `repeating+` timer source for each key, by keysym; see
    /// `long_press_timers`.
    pub repeat_timers:
        std::collections::HashMap<u32, smithay::reexports::calloop::RegistrationToken>,

    /// Buttons waiting to decide `click+` or `drag+` on release: the action,
    /// where the pointer was when the button went down, and which of the two
    /// the binding is.
    pub pending_click:
        std::collections::HashMap<u32, (crate::binding::Action, Point<f64, Logical>, bool)>,

    /// How far the pointer may move between a press and its release before a
    /// `click+` binding stops being a click. Hyprland's `drag_threshold`.
    pub drag_threshold: f64,

    /// Keybindings. Almost all of them are passthroughs to the shell.
    pub bindings: Vec<crate::binding::Binding>,
    /// Configured discrete gestures and the captured sequence in progress.
    pub gestures: Vec<crate::input::GestureBinding>,
    /// Gesture kinds the shell currently owns as live sequences.
    pub live_gestures: Vec<viewport_ipc::GestureCaptureSpec>,
    pub gesture: Option<crate::input::GestureState>,
    /// Three fingers resting on the touchpad, and when they went down.
    ///
    /// A three-finger swipe is reported by libinput as a hold that was
    /// cancelled once the fingers moved, so the only way to tell a swipe from
    /// a hold-and-drag is to remember the hold and time what follows: see
    /// [`crate::input::HoldArm`].
    pub hold_arm: Option<crate::input::HoldArm>,
    /// Milliseconds three fingers must rest before the motion that follows
    /// drags the focused window rather than running a swipe. Zero disables
    /// the gesture. Absent in the config is
    /// [`crate::input::HOLD_DRAG_DEFAULT_MS`].
    pub hold_drag_ms: u32,
    /// The newest cumulative live-gesture update, waiting for the end of the
    /// event-loop turn.
    ///
    /// A touchpad reports at 100-250 Hz, and every update costs a JSON encode,
    /// a write per shell client and one JS evaluation in the shell. The
    /// payload is cumulative since the matching `GestureBegin`, so only the
    /// last update before a frame can be observed — each new one replaces this
    /// instead of being sent on its own. `notify` drains it before every other
    /// event and the main loop drains it once per turn; see
    /// [`ViewportState::flush_pending_gesture`].
    pub pending_gesture: Option<viewport_ipc::Event>,

    /// The pages the in-process engine is drawing, once they have started.
    ///
    /// A list for the same reason `shell_clients` is one: `--url` on a session
    /// with more than one monitor is that page on the first screen and the
    /// shipped desktop on the rest. Empty, or one entry, everywhere else.
    #[cfg(feature = "wpe")]
    pub shells: Vec<crate::shell::Page>,

    /// Wakes the loop when the shell posts something.
    #[cfg(feature = "wpe")]
    pub shell_ping: Option<smithay::reexports::calloop::ping::Ping>,

    /// A renderer of the compositor's own, for copying WebKit's frames into
    /// buffers it owns. Independent of the backend — see `start_shell`.
    ///
    /// The same two-armed renderer the display uses, and for the same reason.
    /// This was a `VulkanRenderer` and opened whatever Vulkan device existed,
    /// which in a virtual machine is lavapipe: it owns no DRM node, imported
    /// WebKit's buffer without complaining, copied nothing anybody could see,
    /// and left a grey desktop with frames arriving and no error anywhere. A
    /// copy is only meaningful on the device that owns the buffers.
    #[cfg(feature = "wpe")]
    pub shell_renderer: Option<crate::udev::Gpu>,
    /// What the copy's target buffer is allocated from. GLES cannot allocate a
    /// DMA-BUF itself, and asking the renderer for one is what tied this to
    /// Vulkan in the first place.
    #[cfg(feature = "wpe")]
    pub shell_allocator:
        Option<smithay::backend::allocator::gbm::GbmAllocator<smithay::backend::drm::DrmDeviceFd>>,
    /// Whether opening a renderer for the shell's copy has already failed, so
    /// it is not attempted once per frame for the rest of the session.
    #[cfg(feature = "wpe")]
    pub shell_copy_refused: bool,
    /// The host's shortcuts, held back while this nested window has the
    /// keyboard. `None` when not nested, or when the host does not offer the
    /// protocol. See `crate::capture`.
    pub capture: Option<crate::capture::Capture>,
    /// Which engine draws the desktop.
    pub shell_backend: crate::shell_backend::ShellBackend,
    /// Whether that came from the command line, which the config file must not
    /// override.
    pub shell_backend_from_flag: bool,
    /// The shell as a client of this compositor, for the backend that runs it
    /// out of process. Never set at the same time as `shell`: one desktop, one
    /// engine drawing it.
    ///
    /// A list rather than one, because `--url` on a session with more than one
    /// monitor runs the page asked for on the first screen and the shipped
    /// desktop on the rest — two processes, two pages, two rectangles. See
    /// `shell_client::plan_shells`. Everything else is one entry long.
    pub shell_clients: Vec<crate::shell_client::ClientShell>,
    /// The ones that have crashed and are waiting out a backoff before being
    /// started again. See `shell_client::restart_backoff`.
    pub pending_shells: Vec<crate::shell_client::PendingShell>,
    /// The id the next shell process is given, so a restarted one is not
    /// mistaken for the process it replaced.
    pub next_shell_id: u32,
    /// Where the page whose message is being dispatched begins, in the
    /// layout's coordinates.
    ///
    /// A page lays out in its own document, which starts at (0, 0) wherever the
    /// page itself is; the compositor places windows in the layout. See
    /// `ipc_dispatch`, which sets this, and `apply::view_layout`, which is the
    /// reason it exists. Zero for anything that is not a shell.
    pub dispatch_origin: smithay::utils::Point<i32, Logical>,
    /// The socket client whose message is being applied, or 0 for nobody in
    /// particular.
    ///
    /// Set by `ipc_dispatch_at` around a dispatch, exactly as
    /// `dispatch_origin` is, so `apply::reject` can answer the client that
    /// sent the message instead of every client listening. Zero outside a
    /// dispatch, which is what makes the config file's own rejections —
    /// which nobody in particular asked for — broadcasts.
    pub dispatch_client: u64,
    /// Whether a page named by `--url` spans every monitor rather than taking
    /// the first one and leaving the rest to the desktop.
    ///
    /// Off, because "that site on my monitor" is what asking for a page
    /// usually means. On for a shell being developed, which is one page across
    /// the whole desk by definition — `--url-span`.
    pub shell_url_spans: bool,
    /// The terminal drawn as the wallpaper, when one was asked for.
    ///
    /// A client like any other, drawn under the shell and given no input at
    /// all — `crate::background` says why.
    pub background_terminals: Vec<crate::background::BackgroundTerminal>,
    /// The command line they are started with, and the switch that turns the
    /// whole thing on: `None` is a desktop with an ordinary wallpaper.
    pub background_command: Option<String>,
    /// Whether the "this shell paints an opaque background" refusal has been
    /// said. Once per session, not once per monitor per layout change.
    pub background_backend_warned: bool,
    /// The monitor whose wallpaper terminal currently has the keyboard, when
    /// one does.
    ///
    /// Only ever set by `toggle_background_focus`, which is only ever reached
    /// from a keybinding or the equivalent request. Nothing else in the
    /// compositor can put focus here — see `crate::background`.
    pub background_focused: Option<String>,
    /// The view that had the keyboard before, so the same chord gives it back.
    pub focus_before_background: Option<u32>,
    /// The terminal Mod4+Return opens, resolved from the config file and the
    /// environment. Kept because `--background-terminal` with no command means
    /// "that one", and the keymap is built from it and then thrown away.
    pub terminal: String,
    /// Whether the out-of-process shell has already been told it is painting
    /// into shared memory. Once per shell, not once per frame.
    pub shell_shm_warned: bool,
    /// How many frames the shell has painted. Both backends count into this —
    /// WebKit handing over a buffer and a client committing one are the same
    /// event from here — which is what makes a rate out of it comparable
    /// across engines.
    pub shell_frames: u64,
    /// How many frames the page running the desktop has committed.
    ///
    /// `shell_frames` counts every page, which is what the rate above wants.
    /// This counts only the page that draws the built-in lock screen, because
    /// `lock_screen_is_drawing` must ask whether *that* page painted after it
    /// said it had drawn one. A `--url` page painting on another monitor is
    /// not evidence about the desktop, and counting it was a stalled desktop's
    /// stale pre-lock buffer shown as a lock screen.
    pub shell_desktop_frames: u64,
    /// The last count and when it was taken, for turning the total into a
    /// rate. `None` until the first tick, which is the sample that has nothing
    /// to compare against.
    pub shell_rate_mark: Option<(u64, std::time::Instant)>,
    /// Whether that rate is worth a line a second in the log.
    ///
    /// Off by default: a desktop that is painting is *supposed* to paint, and
    /// a line a second saying so is noise in every log anyone reads for
    /// another reason. `VIEWPORT_SHELL_RATE=1` turns it on, which is what
    /// scripts/bench-shell.py sets.
    pub shell_rate_verbose: bool,
    /// When each recent shell frame arrived, for the gap metric.
    ///
    /// Empty on a desktop nobody is measuring — `note_shell_frame` repeats the
    /// gate above before it reads a clock — and what fills it is
    /// `crate::shell_pacing`, which also says what a hitch and a stall are.
    pub shell_pacing: ShellPacing,
    /// Shell rectangles lifted above windows (`shell.overlay`) along with
    /// their stable element/blur ids, pointer hit regions, and commit counter.
    pub shell_overlays: frame_barriers::ShellOverlays,

    /// The pointer image: the client's own surface where one is set, the
    /// theme's otherwise. Nothing draws a cursor unless this says what.
    pub cursor_status: smithay::input::pointer::CursorImageStatus,

    /// What a tablet tool asked its cursor to be, while it is in proximity.
    ///
    /// Separate from `cursor_status`, and not a replacement for it: the pen
    /// and the mouse are two devices sharing one visible cursor, and a
    /// drawing application setting a crosshair for the pen has said nothing
    /// about what the mouse should look like. Set on `set_cursor` from the
    /// tool, and cleared when the pen leaves proximity — a pen lifted away
    /// from the tablet is no longer the thing choosing the picture, and
    /// leaving its choice up would strand a crosshair under a mouse that has
    /// moved somewhere else entirely.
    pub tablet_cursor_status: Option<smithay::input::pointer::CursorImageStatus>,
    /// The xcursor theme, loaded on first use.
    pub cursor_theme: crate::cursor::Theme,
    /// Whether the missing-theme warning has been said. Once is a diagnosis;
    /// every frame is a flood.
    pub cursor_warned: bool,
    /// Taking the pointer image away once it has been still for long enough.
    /// Off unless `cursor.hide_after_ms` asks for it.
    pub cursor_hide: crate::cursor::Hide,
    /// The screen magnifier. Off until a chord turns it on, and off is what
    /// `Default` gives, so a session that never presses one pays nothing —
    /// `is_on()` is the only thing the render path asks. See
    /// [`crate::magnify`].
    pub magnifier: crate::magnify::Magnifier,
    /// Whether that deadline is already armed, so a thousand motion events do
    /// not arm a thousand timers.
    pub cursor_hide_armed: bool,
    /// One-shot deadline timer for hiding the pointer when idle.
    pub cursor_hide_timer: crate::timer::DeadlineTimer<Self>,
    /// One-shot deadline timer for the next frame of an animated cursor.
    ///
    /// The theme says how long each frame lasts; this is armed for the frame
    /// currently on the screen and re-armed by its own expiry, so a spinner
    /// keeps turning on a desktop where nothing else is drawing. See
    /// [`Self::arm_cursor_frame`].
    pub cursor_frame_timer: crate::timer::DeadlineTimer<Self>,
    /// The position the pointer was at when focus last changed via
    /// `follow_mouse`. Used to enforce the distance threshold so small
    /// tremors do not cause focus churn.
    pub follow_mouse_pos: Option<smithay::utils::Point<f64, smithay::utils::Logical>>,
    /// Whether keyboard focus follows the pointer (from `cursor.follow_mouse`).
    pub follow_mouse: bool,
    /// Minimum pointer travel before focus changes (from
    /// `cursor.follow_mouse_threshold`).
    pub follow_mouse_threshold: f64,
    /// How many logical pixels each side of a window's bounding box is
    /// inset by before the hover focus test accepts the pointer (from
    /// `cursor.follow_mouse_shrink`). Zero is the whole box, as the hover
    /// test has always seen it; the click path never reads this.
    pub follow_mouse_shrink: f64,
    /// Whether the compositor refrains from warping the pointer (from
    /// `cursor.no_warps`). Gates the workspace-switch warp below; mode 2 of
    /// that warp overrides it.
    pub no_warps: bool,
    /// Whether a workspace switch warps the pointer to the window focused
    /// there (from `cursor.warp_on_change_workspace`). 0 off, 1 on, 2 force.
    pub warp_on_change_workspace: u8,
    /// A workspace switch just happened and the warp it asks for is owed to
    /// the next window the shell focuses.
    ///
    /// The shell publishes the new active workspace in `workspace.list` from
    /// inside `relayoutAll`, then focuses the first window on it — so the
    /// switch is observed before the focus that names the warp's target. This
    /// one-shot bridges the two: armed when the active set changes and the
    /// policy wants a warp, consumed by the next `focus_view`, and cleared by
    /// `shell.focus` when the workspace is empty and there is nothing to warp
    /// to. Taking it on the first focus rather than holding it means a later,
    /// unrelated focus cannot inherit a warp nobody asked for.
    pub pending_workspace_warp: bool,
    /// Snapshots owed for windowsOut: detached immediately when a view closes
    /// so it leaves `views` and `space` at once, then turned into a `Ghost` on
    /// the next render pass. See `crate::ghost` and `state/ghost.rs`.
    pub closing_views: Vec<crate::state::ghost::ClosingView>,
    /// The kept frames of closed windows, fading out under the windowsOut
    /// motion. Drawn by `render::build`, expired by the frame builder.
    pub ghosts: Vec<crate::ghost::Ghost>,
    /// One-shot deadline timer for the next ghost/fade step.
    ///
    /// A close fade, a `fadeDim` ease and a `fadePopups` arrival are all
    /// sampled from the clock when a frame is built, and on an idle desk no
    /// frame is built: nothing commits, so no flip chain runs to the next
    /// vblank. This timer is what asks for the following frame, armed from
    /// each presented `Frame` the way the animated cursor's is and stopping
    /// itself when nothing is in flight. See `arm_fade_pacing`.
    pub fade_timer: crate::timer::DeadlineTimer<Self>,
    /// Whether that pacing step is already armed, so a presented frame does
    /// not arm one timer per frame for a step already owed.
    pub fade_watch: bool,

    /// When the shell last moved a window, so a diagnostic capture can wait
    /// for the open animation to finish. Five shell frames is the middle of
    /// it, where the client has not yet processed its configure.
    pub last_layout: Option<std::time::Instant>,

    /// An output whose contents changed but which has no frame in flight.
    ///
    /// Rendering is driven by vblank and vblank stops when nothing is
    /// submitted, so a client that paints while the screen is still has
    /// nothing to wake the loop for it. Without this a window updates only
    /// when something unrelated happens to cause a frame.
    pub needs_render: bool,
    /// Outputs that need a frame, when it is known which ones do. `needs_render`
    /// means all of them, and stays the answer for anything that changes the
    /// desktop as a whole; this is for the cases that know better, such as a
    /// pacing barrier released for one screen's windows.
    pub dirty_outputs: std::collections::HashSet<crate::udev::OutputId>,

    /// A placed window is waiting to be carried by a submitted frame.
    ///
    /// Set by `view.layout`, cleared when `settle_undrawn_views` finds nothing
    /// left to watch. A bool rather than a scan on every turn of the loop,
    /// which is where it is read.
    pub undrawn_pending: bool,

    /// A window is waiting for the fade that put it at zero opacity to finish.
    ///
    /// Set when the shell sends `view.opacity 0`, cleared when
    /// `settle_see_through_views` finds nothing left at zero. A bool for the
    /// same reason as the one above: the scan behind it stays off the ordinary
    /// turn of the loop.
    pub see_through_pending: bool,

    /// The stack is owed a `restack`, and the colour-management clients are
    /// owed a look at whether their screen changed under them.
    ///
    /// Both used to run at the end of every `view.layout`, and the shell sends
    /// one of those per window per animation frame — so a desktop with eight
    /// windows sliding across it did the whole of `restack` and the whole of
    /// `notify_surface_colour` eight times for one frame of one animation, when
    /// the answer only has to be right once, by the time anything looks. See
    /// `settle`.
    pub needs_restack: bool,
    pub needs_colour_notify: bool,

    /// Views whose own layout changed since the last `settle`, and whose
    /// foreign-toplevel output lists are therefore owed a look.
    ///
    /// This used to be one bool, and `sync_foreign_outputs` walked every view
    /// whenever it was set. The shell lays a window out per animation frame,
    /// so a frame that moved one window paid `outputs_for_element` for all of
    /// them — and that helper scans the whole space twice and collects a
    /// fresh output list per call. Recording the ids makes the pass
    /// proportional to the views that actually moved. Outputs changing under
    /// the windows is a different event: `notify_output_layout` and
    /// `remap_placed_views` still take the full pass.
    ///
    /// A `Vec` rather than a set: at most one entry per view is ever held, and
    /// a batch is a handful of u32 compares, so the linear membership check is
    /// cheaper than hashing. `layout.id` is not an index, so the ids are looked
    /// up again when the work is done; one that no longer names a view is
    /// skipped — a window can close between its last layout and the settle.
    pub foreign_outputs_dirty: Vec<u32>,
    /// Nesting depth of an active IPC / shell-drain batch that coalesces
    /// configure events per view until [`Self::end_configure_batch`].
    pub configure_batch_depth: usize,
    pub pending_configure_views: Vec<u32>,

    /// wp_color_management_v1. Smithay has no handler for it, so the
    /// implementation is in crate::color_management.
    pub color_management: crate::color_management::ColorManagementState,
    /// wp_color_representation_v1: what a client says its Y'CbCr code words
    /// mean, since the DMA-BUF does not carry it. The implementation is in
    /// crate::color_representation; the renderer reads the result off the
    /// surface at import.
    pub color_representation: crate::color_representation::ColorRepresentationState,
    /// ext-background-effect-v1, absent until a backend has proved it can
    /// execute the blur it would advertise.
    pub background_effect_state: Option<smithay::wayland::background_effect::BackgroundEffectState>,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    /// xdg-dialog-v1: a client saying outright that a window is a dialog.
    ///
    /// Held rather than dropped, because dropping it takes the global down —
    /// and without the global the hint is never set, so every dialog is back to
    /// being inferred from whether it has a parent.
    pub _xdg_dialog_state: smithay::wayland::shell::xdg::dialog::XdgDialogState,
    /// xdg-system-bell: a client asking the desktop to make a noise.
    pub _system_bell_state: smithay::wayland::xdg_system_bell::XdgSystemBellState,
    /// xdg-toplevel-tag: what a client calls its own windows, so a session can
    /// tell two of them apart.
    pub _toplevel_tag_state: smithay::wayland::xdg_toplevel_tag::XdgToplevelTagManager,
    /// wp-pointer-warp: a client moving the pointer inside its own surface.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub pointer_warp_state: smithay::wayland::pointer_warp::PointerWarpManager,
    /// wlr-layer-shell: bars, launchers, notification daemons. Not the
    /// shell's business — a layer surface asks for an edge, not a layout.
    pub layer_shell_state: smithay::wayland::shell::wlr_layer::WlrLayerShellState,
    /// Middle-click paste. A separate clipboard from the ordinary one, and
    /// the one X11 applications and terminals expect.
    pub primary_selection_state:
        smithay::wayland::selection::primary_selection::PrimarySelectionState,
    /// Clipboard managers, which need to watch selections they do not own.
    pub data_control_state: smithay::wayland::selection::wlr_data_control::DataControlState,
    /// ext-data-control-v1: the same, standardised.
    pub ext_data_control_state: smithay::wayland::selection::ext_data_control::DataControlState,
    /// Something asking the session not to go idle — a video player.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub idle_inhibit_state: smithay::wayland::idle_inhibit::IdleInhibitManagerState,
    /// Clients that want to know when the session went idle, rather than
    /// asking the compositor to act on it.
    pub idle_notifier_state: smithay::wayland::idle_notify::IdleNotifierState<Self>,
    /// Surfaces that have been asked to hold idle off, with how many
    /// inhibitors each still holds. Kept because a dead or hidden one must
    /// stop counting, and the client will not say so. The count is per
    /// surface because each `zwp_idle_inhibitor_v1` has its own destroy
    /// request: destroying one must not release the others on that surface.
    pub idle_inhibitors: Vec<(
        smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        u32,
    )>,

    /// Buffer scaling and cropping, which a client uses to present a video at
    /// one size from a buffer of another without a copy.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub viewporter_state: smithay::wayland::viewporter::ViewporterState,
    /// When a frame actually reached the screen, which is what a video player
    /// synchronises audio against.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub presentation_state: smithay::wayland::presentation::PresentationState,
    /// A one-pixel buffer, so a client can fill a region with a colour without
    /// allocating one.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub single_pixel_state: smithay::wayland::single_pixel_buffer::SinglePixelBufferState,
    /// Fractional scaling: a client drawing at 1.25 rather than at 1 or 2.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub fractional_scale_state: smithay::wayland::fractional_scale::FractionalScaleManagerState,

    /// Pointer capture, and the relative motion a game reads instead of a
    /// position. Both are needed together: a lock with no relative motion
    /// leaves a game unable to turn at all.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub pointer_constraints_state: smithay::wayland::pointer_constraints::PointerConstraintsState,
    /// Where a locked client wants the cursor to reappear once the lock ends,
    /// surface-local, with the surface that asked.
    ///
    /// Held rather than acted on: the hint takes effect *when the lock is
    /// deactivated*, not when it arrives. XWayland re-sends it on every
    /// relative motion event while a game holds the pointer, so applying it
    /// on arrival would move the cursor — and send absolute motion to a
    /// client that asked for none — thousands of times a second.
    pub cursor_position_hint: Option<(WlSurface, Point<f64, Logical>)>,
    /// The last confinement a motion resolved, with its surface and origin.
    ///
    /// Xwayland's grab mirror is destroyed and rebuilt mid-capture, so a
    /// motion can arrive in the window between one constraint and the next
    /// and resolve to no confinement at all. Falling back to the remembered
    /// region keeps a confined cursor held at the output edge in that
    /// window instead of letting it cross to the next monitor. Cleared when
    /// the constraint is genuinely removed; see
    /// `input::ViewportState::pointer_constraint`.
    pub remembered_confinement: Option<crate::input::RememberedConfinement>,
    /// How many hints have arrived, for `VIEWPORT_POINTER_DEBUG` to report
    /// every hundredth rather than every one.
    pub cursor_position_hints: u64,
    /// Serials the compositor issued for input events a person performed — a
    /// key, a pointer button, a touch, a pen tip — and when each was issued.
    ///
    /// `xdg-activation` token data names a serial the minting client says was
    /// the action that prompted the activation, and Smithay checks only that
    /// the token exists. A serial is evidence of a real event only if it is
    /// one this compositor issued and is recent, so a client-minted token is
    /// checked against this list (see `request_activation` in
    /// `handlers/mod.rs`). Bounded and pruned on use; the age window matches
    /// the token's own freshness bound.
    pub user_action_serials: Vec<(smithay::utils::Serial, std::time::Instant)>,
    /// How many relative motions have arrived, for the same reason.
    pub pointer_motions: u64,
    /// What the motion path last decided about capture, so a change of state
    /// can be logged and a million unchanged deltas cannot.
    pub pointer_capture: Option<String>,
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub relative_pointer_state: smithay::wayland::relative_pointer::RelativePointerManagerState,
    /// ext-foreign-toplevel-list-v1: the window list, for anything outside the
    /// compositor. The shell already knows every window because it is drawing
    /// them; a taskbar or a switcher written as an ordinary client does not.
    pub foreign_toplevel_state: smithay::wayland::foreign_toplevel_list::ForeignToplevelListState,
    /// wlr-screencopy: screenshots and recording. Smithay implements it
    /// nowhere, so the dispatch is in `screencopy.rs`.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub screencopy_state: crate::screencopy::ScreencopyState,
    /// cursor-shape-v1: a client naming a cursor rather than drawing one.
    ///
    /// Kept only because the global has to outlive the display: nothing reads
    /// it, because a named shape arrives through `SeatHandler::cursor_image`
    /// like any other cursor.
    pub _cursor_shape_state: smithay::wayland::cursor_shape::CursorShapeManagerState,
    /// content-type-v1 and alpha-modifier-v1. Both are read where they are
    /// used — the content type by whatever decides about tearing, the alpha by
    /// Smithay's surface element — so neither is touched again after this.
    pub _content_type_state: smithay::wayland::content_type::ContentTypeState,
    pub _alpha_modifier_state: smithay::wayland::alpha_modifier::AlphaModifierState,
    /// tearing-control-v1: a client choosing latency over a whole frame.
    pub tearing_state: crate::tearing::TearingControlState,
    /// tablet-v2: drawing tablets, with pressure and tilt.
    pub _tablet_state: smithay::wayland::tablet_manager::TabletManagerState,
    /// pointer-gestures-v1: touchpad pinch, swipe and hold. Kept because the
    /// global has to outlive the display; the events go through the pointer.
    pub _pointer_gestures_state: smithay::wayland::pointer_gestures::PointerGesturesState,
    /// keyboard-shortcuts-inhibit-v1: a client asking for the chords the
    /// compositor would otherwise take.
    pub keyboard_shortcuts_inhibit_state:
        smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
    /// The inhibitors handed out, because Smithay's state offers no way to
    /// look one up by surface and the question asked on every key press is
    /// "does the surface with the keyboard have one".
    pub shortcut_inhibitors:
        Vec<smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor>,
    /// text-input-v3, input-method-v2 and virtual-keyboard-v1: the three
    /// halves of an input method. Kept because the globals have to outlive the
    /// display; the conversation itself is Smithay's, and reaches the
    /// compositor only as a popup to place.
    pub _text_input_state: smithay::wayland::text_input::TextInputManagerState,
    pub _input_method_state: smithay::wayland::input_method::InputMethodManagerState,
    pub _virtual_keyboard_state: smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState,
    /// virtual-pointer-v1: a client moving, clicking and scrolling the seat's
    /// pointer as though a mouse were attached. Kept because the global has to
    /// outlive the display; the events reach the compositor through the
    /// handler in `input.rs`. Offered only to native clients — see the
    /// `trusted_native` filter below.
    pub _virtual_pointer_state: smithay::wayland::virtual_pointer::VirtualPointerManagerState,
    /// The virtual keyboards whose uploaded keymap is on the seat, by device
    /// id.
    ///
    /// A client's keycodes only mean anything under the keymap it uploaded, so
    /// that one has to be the seat's while its keys are read — and the seat's
    /// own cannot be read back out (see `keyboard_config`), so what is owed
    /// when the last of these goes is a re-apply of the configured one, which
    /// `restore_keyboard_keymap` in `state/config_apply.rs` does.
    ///
    /// A set of device ids rather than a flag: two virtual keyboards can be up
    /// at once, and one going away must not take the other's keymap off the
    /// seat — its keycodes would then be read under the wrong one for the rest
    /// of its life. See the handler in `input.rs`.
    pub virtual_keyboard_keymaps: std::collections::HashSet<String>,
    /// Whether the client with keyboard focus had an active text-input, last
    /// time `sync_osk_wanted` in `input.rs` checked. Mirrored to the shell as
    /// `osk.wanted` only when it changes, which is what this is kept for: the
    /// check itself is cheap enough to run on every commit, but a message the
    /// shell was not going to act on differently is not free once WebKit has
    /// to receive and parse it.
    pub osk_wanted: bool,
    /// What `osk` in the config file said: whether the keyboard may raise
    /// itself, and whether the chord still works if it may not. Read by
    /// `sync_osk_wanted` in `input.rs`; see `config::OskMode` for what each
    /// value means and why a boolean could not say it.
    pub osk_mode: crate::config::OskMode,
    /// What `xwayland.scale` in the config file said. Read exactly once, by
    /// [`Self::start_xwayland`], which runs after `apply_config` and before
    /// the event loop turns; a reload moves this and nothing else, for the
    /// reason `config::XwaylandConfig::scale` gives.
    pub xwayland_scale: crate::config::XwaylandScale,
    /// Whether a touch-capable input device has ever been seen on this seat,
    /// from `DeviceCapability::Touch` on an `InputEvent::DeviceAdded` in
    /// `input.rs`. Sticky rather than a live count: `seat.add_touch()` in
    /// `Self::new`, below, gives every seat a `wl_touch` unconditionally, so
    /// unlike a tablet this cannot be read off the seat itself, and a
    /// touchscreen unplugged mid-session should not suddenly stop the
    /// keyboard it was raising a moment before.
    ///
    /// This is what `OskMode::Auto` actually decides on: raising the
    /// keyboard for every focused text-input regardless of hardware, which
    /// is what this compositor did before this field existed, is right for a
    /// tablet and wrong for the desk that has a keyboard and a mouse and
    /// nothing else — and there is no way to tell the two apart from the
    /// config file alone, since both would leave `osk` unset.
    pub osk_touch_seen: bool,
    /// ext-image-capture-source-v1 and ext-image-copy-capture-v1: the
    /// standardised replacement for wlr-screencopy, and what a current
    /// xdg-desktop-portal reaches for first.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub image_capture_source_state: smithay::wayland::image_capture_source::ImageCaptureSourceState,
    pub output_capture_source_state:
        smithay::wayland::image_capture_source::OutputCaptureSourceState,
    pub toplevel_capture_source_state:
        smithay::wayland::image_capture_source::ToplevelCaptureSourceState,
    pub image_copy_capture_state: smithay::wayland::image_copy_capture::ImageCopyCaptureState,
    /// The capture sessions, held for the same reason as the sources: a
    /// dropped session sends `stopped` to its client, so letting one go is
    /// telling a recorder the compositor has stopped capturing.
    pub capture_sessions: Vec<smithay::wayland::image_copy_capture::Session>,
    /// The capture sources handed out, held so they outlive the client's own
    /// object. A client destroys the source as soon as it has a session — the
    /// protocol allows exactly that — and the source is reference counted, so
    /// dropping the compositor's copy stops the session the moment the client
    /// tidies up after itself.
    pub capture_sources: Vec<smithay::wayland::image_capture_source::ImageCaptureSource>,
    /// The GPU a client may allocate a capture buffer on, and the formats it
    /// may use — whichever backend is running fills this in, because they know
    /// different renderers and different nodes.
    pub capture_gpu: Option<(
        smithay::backend::drm::DrmNode,
        Vec<smithay::backend::allocator::Format>,
    )>,
    /// Capture frames waiting for the renderer, exactly as screencopy's are:
    /// the copy happens where the renderer is, which is inside a backend.
    pub pending_capture_frames: Vec<PendingCaptureFrame>,
    /// Acquire points this compositor has handed to the renderer/KMS and not
    /// yet seen signal.
    ///
    /// A raw client fence must not be queued ahead of a capture readback: the
    /// renderer waits on it, but the capture's own `sync.wait()` blocks this
    /// thread behind that GPU work. While capture is active a point here means
    /// there is already GPU work ahead of any capture service, so capture is
    /// held back until the point signals. Keyed by the committing surface so a
    /// fast client replaces instead of accumulating; a destroyed surface's
    /// entry is forgotten (it can never commit again), a commit that puts a
    /// buffer no fence describes on screen (SHM, null, or a dmabuf on its
    /// implicit fence) drops it too, and the map is bounded on insert by
    /// giving up a point whose fence has already signalled before a live
    /// one — a signalled point is a dead entry no capture needs to wait
    /// behind — so a client that only ever creates surfaces cannot pin
    /// capture forever.
    pub carried_acquire_points:
        std::collections::HashMap<ObjectId, smithay::wayland::drm_syncobj::DrmSyncPoint>,
    /// A capture retry tick is armed. Only one may be outstanding, so a gate
    /// that refuses capture cannot arm one per render pass.
    pub capture_retry_armed: bool,
    /// linux-drm-syncobj-v1: a client saying when its buffer is ready rather
    /// than the kernel guessing. Absent on a GPU that cannot do it, and on
    /// the nested backend, which has no DRM device of its own.
    pub syncobj_state: Option<smithay::wayland::drm_syncobj::DrmSyncobjState>,
    /// wlr-foreign-toplevel-management: the window list a taskbar or a
    /// switcher can act on. The read-only ext protocol is beside it and
    /// describes the same windows.
    pub foreign_management_state: crate::foreign_toplevel::ForeignToplevelState,
    /// The screencast portal's streams, one per source a client is watching,
    /// and the PipeWire connection they live on. Absent until something asks
    /// to share a screen: a desktop nobody is sharing should not hold a
    /// connection open.
    pub pipewire: Option<crate::screencast::stream::Pipewire>,
    pub casts: Vec<crate::screencast::Cast>,
    /// The libei sockets handed out by the remote-desktop portal's
    /// ConnectToEIS, one per session that asked for one. See [`crate::libei`]
    /// — in particular for why a connection is remembered at all, which is
    /// that closing the session has to be able to close the socket.
    pub eis: crate::libei::Connections,
    pub input_capture_shared: crate::input_capture::Shared,
    pub input_capture_signals: crate::input_capture::Signals,
    pub input_capture_connections: crate::input_capture::Connections,
    /// The keymap the seat is using, as the config file described it.
    ///
    /// Kept because a keymap cannot be read back out of a seat in a form
    /// anything else can be given: `add_keyboard` takes an `XkbConfig` and
    /// hands back a handle, and a libei client has to be sent the *same*
    /// description or it composes keycodes against a layout this desk does not
    /// type in. Empty until a config file names one, which is the built-in
    /// keymap — the same default `Seat::add_keyboard` was given at startup.
    pub keyboard_config: crate::config::KeyboardConfig,
    /// A window being dragged with the pointer, and what the drag is doing to
    /// it.
    pub pointer_drag: Option<PointerDrag>,
    /// Whether the pointer focus needs re-hit-testing once the pointer has
    /// come back out of Smithay's grab along with its lock. Set by
    /// `finish_pointer_drag`; drained by `flush_pointer_refresh`.
    pub pointer_refresh_pending: bool,
    /// Whether the pointer is over the shell rather than over a client.
    ///
    /// Kept because the transitions are what matter: the shell has to be told
    /// when the pointer leaves it, or a `:hover` stays lit under whatever the
    /// pointer moved on to.
    pub pointer_on_shell: bool,
    /// Buttons pressed on the shell hold the pointer until they are released.
    ///
    /// Without it, dragging the divider between two windows breaks the moment
    /// the cursor crosses onto a window: hit-testing would start routing motion
    /// to that client and the shell would never see the rest of the drag.
    /// Wayland gives clients an implicit grab for exactly this reason
    /// (`src/input.c:237`).
    ///
    /// A list rather than a flag: two buttons can be down over the page at
    /// once, and clearing the grab on the first release left the page holding
    /// the second button for ever.
    pub shell_grabbed_buttons: Vec<crate::input::ShellGrab>,
    /// The chooser that is up, while an application is waiting to be told what
    /// it may share.
    pub picker: Option<crate::screencast::Picker>,
    /// Which request the next chooser is for. Rising rather than reused so a
    /// stale answer — a timer that fired while the user was still deciding —
    /// cannot be applied to the chooser that replaced it.
    next_pick: u32,
    /// Shares begun and not yet answered, each with the deadline that refuses
    /// it if PipeWire never names its node. The stream is already in `casts`;
    /// what waits here is the reply, and the right to tear down what would
    /// otherwise be a stream nobody can reach.
    pending_shares: Vec<PendingShare>,
    /// Which deadline the next share gets. Rising for the same reason as
    /// `next_pick`: an answer must never land on the share that replaced it.
    next_share: u64,
    /// wlr-output-power-management: what wlopm and a lid-close script speak.
    pub output_power_state: crate::output_power::OutputPowerState,
    /// wlr-gamma-control: what wlsunset and gammastep speak. Smithay
    /// implements it nowhere, so the dispatch is in `gamma.rs`.
    pub gamma_state: crate::gamma::GammaControlState,
    /// The ramp each output is wearing, so a VT switch back can put it on
    /// again: the kernel resets gamma when the session is handed over, and a
    /// night-light client has no way to know it happened.
    pub gamma_ramps: std::collections::HashMap<String, crate::gamma::Ramp>,
    /// The calibration ramp from each output's ICC profile, applied under
    /// whatever a client asks for. Kept separately so a night-light client
    /// taking over — and letting go — does not lose the monitor profile.
    pub gamma_vcgt: std::collections::HashMap<String, crate::gamma::Ramp>,
    /// Hyprland's `render:cm_enabled`: whether the colour management pipeline
    /// runs at all. Read once at startup — the global status is decided here —
    /// and a reload that changes it says a restart is needed.
    pub cm_enabled: bool,
    /// Hyprland's `render:cm_auto_hdr`: `0` off, `1` HDR for a fullscreen
    /// window that asks, `2` the same with the display's EDID primaries (drawn
    /// as BT.2020 here, which is the same picture this compositor can make).
    pub cm_auto_hdr: u8,
    /// The outputs this code switched into HDR, and the view that caused it.
    ///
    /// Only the switches this code made are undone: a monitor in HDR because
    /// somebody asked for it stays there. See `sync_auto_hdr`.
    pub auto_hdr: std::collections::HashMap<String, u32>,
    /// Whether the set of fullscreen windows has moved since the last
    /// `sync_auto_hdr`, so the ordinary loop turn does not scan for nothing.
    /// Also set by the retry timer, because a switch the connector refused is
    /// owed another attempt and no window change is coming to ask for one.
    pub auto_hdr_pending: bool,
    /// How many of `AUTO_HDR_RETRIES` attempts a refused switch has had. Reset
    /// by a turn that refuses nothing, so the bound is on one run of refusals
    /// rather than on the session.
    pub auto_hdr_retries: u32,
    /// Hyprland's `render:cm_sdr_eotf`: what a surface's buffers are assumed
    /// to contain when the client declared no image description. An output
    /// with an ICC profile always assumes sRGB — see `render_pass`.
    pub cm_sdr_eotf: viewport_vulkan::color::SdrEotf,
    /// The colour cube each output's ICC profile was baked into, with the
    /// token that names it to the renderer.
    ///
    /// Kept here rather than baked per frame: the cube is a couple of hundred
    /// kilobytes of floats, and the renderer skips the upload for a token it
    /// already holds.
    pub icc_cubes: std::collections::HashMap<String, crate::icc::Cube>,
    /// The next token handed to a cube. Never reused, so replacing a profile
    /// with an identical one is still a different cube to the renderer.
    pub next_icc_cube_token: u64,
    /// The next generation a cube bake is started under. Never reused, for the
    /// reason in `icc_bakes`.
    pub next_icc_bake_generation: u64,
    /// What each output's ICC profile was when it was last applied: the file
    /// contents behind the calibration ramp and the cube in `icc_cubes`.
    ///
    /// Reloads land on `apply_output_config` for every output every time,
    /// and without this record each one re-reads the file, re-parses the
    /// vcgt, and re-bakes the 33³ cube — work the worker now does off the
    /// loop, but work nonetheless, and it forced a cube re-upload on every
    /// reload however small. Keyed by output name like the two maps above
    /// and reaped with them in `output_removed`: a replugged head starts
    /// unloaded. The entry is written only once its profile is fully
    /// applied (the ramp at once, the cube when the bake lands), so a
    /// profile that was read while its bake was still in flight is not
    /// mistaken for the installed one.
    pub icc_loaded: std::collections::HashMap<String, crate::state::IccLoaded>,
    /// Cube bakes in flight, by output name: the generation each was started
    /// under, so a result that lands after the profile was unloaded or
    /// replaced is dropped instead of installed over the new state.
    ///
    /// A name is present only while a bake for it is expected, and its
    /// generation is minted from `next_icc_bake_generation` — never from the
    /// entry it replaces. Deriving it from the map (`get(name) + 1`) made the
    /// number fall back to 1 as soon as the entry was removed, so load A (1),
    /// unload, load B (1) left the first bake's result matching the second
    /// load's expectation: a cube baked from a profile that had been replaced,
    /// installed under the new one's name. A counter that only ever counts up
    /// makes that impossible by construction, and an absent entry is then the
    /// whole tombstone — no generation to match, so no result installs.
    pub icc_bakes: std::collections::HashMap<String, u64>,
    /// The channel a cube-bake worker answers on, taken at construction and
    /// cloned into each spawn. `None` only before `attach_icc_bakes` runs
    /// (a test-built state), in which case a load falls back to the inline
    /// bake: no loop, nobody to stall, and the semantics are the same.
    pub icc_bake_sender:
        Option<smithay::reexports::calloop::channel::Sender<crate::state::IccBakeResult>>,
    /// wlr-output-management: what kanshi, wlr-randr and wdisplays speak.
    /// Smithay implements it nowhere, so the dispatch is in
    /// `output_management.rs`.
    pub output_management_state: crate::output_management::OutputManagementState,
    /// Copies asked for and not yet made. Served the next time the output
    /// they name is drawn, because that is where its renderer is.
    pub pending_copies: Vec<PendingCopy>,
    pub pending_screenshots: Vec<crate::screenshot::PendingScreenshot>,
    /// Screenshot files written for the portal and not yet taken back.
    ///
    /// Each entry carries when its writer finished publishing it, because the
    /// client on the other end of the portal reply is the only thing that knows
    /// when it has finished reading, and it does not say: a grace period is
    /// what stands in for that, and it starts at the publish rather than at the
    /// reservation. Reaped on the housekeeping tick; see
    /// `capture::reap_screenshot_temps`.
    pub(crate) screenshot_temps: capture::ScreenshotTemps,
    /// Buffers a client has destroyed whose images a renderer may still be
    /// holding.
    ///
    /// The Vulkan renderer keeps one image per `wl_buffer` it has uploaded
    /// from shared memory, so a client that paints every frame is not
    /// reallocated and re-uploaded every frame. Those entries are keyed by the
    /// buffer's object id and there is nothing in a dead id to notice, so the
    /// compositor has to say — and until it did, every shm buffer any client
    /// ever destroyed left its image behind for the life of the session. An
    /// idle desktop hid it, because a client that is not painting is not
    /// making buffers; a screen share does not let anything be idle, which is
    /// how it showed up as VRAM climbing by a couple of hundred megabytes a
    /// minute for as long as a share was open.
    ///
    /// Queued rather than forgotten where it happens: a buffer dies on the
    /// client's dispatch, and the renderer it has to be forgotten from can be
    /// moved out of the state at that moment. Drained once a turn of the event
    /// loop, which is before any of it is moved anywhere.
    pub dead_buffers: Vec<smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer>,
    /// Offscreens kept between captures, by what they are.
    ///
    /// A capture composites into a buffer of its own and reads it back, and
    /// allocating one is a whole screen off the GPU: fifteen megabytes at
    /// 1440p, thirty times a second for as long as a shared-memory screen
    /// share is open. Allocated and freed at that rate it is churn a driver
    /// answers by holding on to memory, which reads as a share that costs a
    /// couple of hundred megabytes of VRAM a minute and gives none of it back.
    ///
    /// `Any` because what a renderer draws into is its own type — a DMA-BUF
    /// for Vulkan, a renderbuffer for GLES — and the capture paths are generic
    /// over it. Let go of when nothing is being captured; see
    /// `release_capture_scratch`.
    capture_scratch: Vec<Box<dyn std::any::Any>>,
    /// ext-session-lock-v1: the screen locker.
    pub session_lock_state: smithay::wayland::session_lock::SessionLockManagerState,
    /// Whether the session is locked. Stays true if the locker dies, because
    /// otherwise killing it would be the way past it.
    pub locked: bool,
    /// Whether this compositor's own shell lock screen is the one holding the
    /// lock.
    ///
    /// [`lock_mode`](Self::lock_mode) says what locking means on this machine;
    /// this says who actually took the session. They come apart whenever an
    /// `ext-session-lock-v1` client locks a session configured for the
    /// built-in screen, and every message gate for the built-in screen asks
    /// this rather than the mode: a shell lock screen this compositor does not
    /// own must not be focused, drawn, or asked for a password.
    pub lock_owned_by_shell: bool,
    /// The `ext-session-lock-v1` instance that owns the session, if an
    /// external locker does.
    ///
    /// Smithay hands `new_surface` surfaces from every lock object, including
    /// lockers that lost the race; only a surface whose lock instance is this
    /// one may enter `lock_surfaces`. See
    /// [`SessionLockHandler::new_surface`](crate::handlers::session_lock::SessionLockHandler::new_surface).
    pub accepted_lock: Option<ExtSessionLockV1>,
    /// When the session was locked, so a locker that never draws can be
    /// noticed rather than leaving a black screen that says nothing.
    pub locked_at: Option<std::time::Instant>,
    pub lock_warned: bool,
    /// One lock surface per output, by output name.
    ///
    /// An external locker's surfaces, and only those. The built-in lock screen
    /// has none: it is drawn out of the shell's own buffer, which is one
    /// buffer across the whole layout and was already there.
    pub lock_surfaces:
        std::collections::HashMap<String, smithay::wayland::session_lock::LockSurface>,
    /// What locking means here: somebody else's locker, or the shell's own
    /// lock screen. Recomputed from `idle.lock_command` on every config load,
    /// so there is one answer and every caller of `lock_session` gets it.
    pub lock_mode: crate::lock::Mode,
    /// Which lock this is, counted up on every one.
    ///
    /// The shell says which lock it has drawn and which lock a password was
    /// typed at, and a message naming any other one is dropped. Without it a
    /// `session.lock.drawn` from the shell process that died at the last lock
    /// would stand in for the new one having drawn, and the compositor would
    /// put a page that is showing the desktop on screen over a locked session.
    pub lock_generation: u64,
    /// The lock the shell has said it has painted, and the desktop page's
    /// committed-frame count when it said so.
    ///
    /// Both halves are the fail-closed rule; see `lock_screen_is_drawing`.
    pub lock_shell_drawn: Option<(u64, u64)>,
    /// The attempt PAM is chewing on, if there is one.
    ///
    /// One at a time. A second Enter while the first is still in the stack is
    /// dropped rather than queued: a queue is a way to spend the compositor's
    /// memory on a locked session, and PAM's failure delay means a queue of
    /// ten is twenty seconds of a lock screen that answers nothing.
    pub lock_attempt: Option<u64>,
    /// Checks a password, on a thread of its own. See `crate::lock`.
    pub authenticator: crate::lock::Authenticator,
    /// xdg-activation. A launcher needs the global to exist before it will
    /// draw at all, quite apart from what activation is for.
    pub xdg_activation_state: smithay::wayland::xdg_activation::XdgActivationState,
    /// A surface one client can hand to another by name, so a dialog opened on
    /// another client's behalf is parented to the window that asked for it
    /// rather than floating loose.
    pub xdg_foreign_state: smithay::wayland::xdg_foreign::XdgForeignState,
    /// wp-fifo: a client asking for its frames to be paced by the display
    /// rather than drawn as fast as it can manage.
    ///
    /// A client that waits on a barrier is *blocked* until the compositor
    /// signals it, so advertising this and never signalling is a client that
    /// paints once and stops. It is signalled in `release_frame_barriers`, and
    /// — the part that was missing the first time — `tick_barriers` keeps a
    /// clock running while any barrier is outstanding, because a blocked
    /// commit produces no damage and this compositor draws on damage.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub fifo_state: Option<smithay::wayland::fifo::FifoManagerState>,
    /// wp-commit-timing: a client asking for a commit to take effect at a
    /// particular time rather than at once. Blocked the same way, released in
    /// the same place, and kept alive by the same tick.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub commit_timing_state: Option<smithay::wayland::commit_timing::CommitTimingManagerState>,
    /// Whether a barrier tick is already armed, so a hundred commits do not
    /// arm a hundred timers.
    pub barrier_tick: bool,
    /// A frame-callback tick is already armed.
    pub frame_clock: bool,
    /// Someone asked for a tick since the last one ran.
    ///
    /// The tick after a commit is not always the one that answers it: frame
    /// callbacks are throttled to one a refresh per surface, so a commit
    /// landing just after a callback went out finds the next tick refusing to
    /// send another. Something has to bring the tick after *that* one around,
    /// and nothing else will — a client waiting on an invitation makes no
    /// damage, and no damage is what stops the clock. So a request is
    /// remembered across one tick.
    pub frame_pending: bool,
    /// When the next screen-share frame is due.
    ///
    /// A share is a stream: it needs a frame whether or not anything on the
    /// desktop has changed, and rendering is otherwise driven by damage. So
    /// the share carries its own deadline, and `cast_timer` wakes for it.
    /// On the share's clock rather than the panel's, which is what makes the
    /// difference between thirty composites a second and two hundred and
    /// forty — see [`ViewportState::pace_casts`].
    pub cast_due: Option<std::time::Instant>,
    /// The timer the frame clock is armed on.
    pub frame_timer: crate::timer::DeadlineTimer<Self>,
    /// The timer the barrier tick is armed on.
    pub barrier_timer: crate::timer::DeadlineTimer<Self>,
    /// The timer the screen-share tick is armed on.
    pub cast_timer: crate::timer::DeadlineTimer<Self>,
    /// The timer the GPU watchdog is armed on.
    pub gpu_timer: crate::timer::DeadlineTimer<Self>,
    /// Whether that watchdog is already armed, so a flip on every output does
    /// not arm a timer per output.
    pub gpu_watch: bool,
    /// The timer a refused auto-HDR switch is retried on.
    pub auto_hdr_timer: crate::timer::DeadlineTimer<Self>,
    /// Whether a retry is already on that timer, so a turn refused twice in a
    /// row arms one attempt for the one that is owed.
    pub auto_hdr_watch: bool,
    /// The path to the active configuration file, if any.
    pub config_file_path: Option<std::path::PathBuf>,
    /// Which top-level settings have been changed at runtime or loaded from
    /// `settings.json`.
    ///
    /// What `config.save` writes down, and nothing else. Saving every field of
    /// `state.config` would copy untouched entries from `config.json` (including
    /// resolved `/nix/store/...` paths) into `settings.json` and permanently
    /// shadow later edits or Home-Manager rebuilds of `config.json`.
    pub settings_touched: std::collections::HashSet<crate::settings::SettingKey>,
    /// Which `input` device entries have been configured at runtime or loaded
    /// from `settings.json`.
    pub input_settings_touched: std::collections::HashSet<String>,
    /// Which monitors have been configured by a message this session.
    ///
    /// What `config.save` writes down, and nothing else. Saving every head
    /// would freeze whatever mode the backend happened to pick for a screen
    /// nobody has an opinion about, and would leave a hand-written `outputs`
    /// block in the config file permanently shadowed by an overlay that only
    /// restates it. A monitor is in here because somebody asked for something
    /// about it.
    pub output_settings_touched: std::collections::HashSet<String>,
    /// Last confirmed `OutputOverlay` for each monitor in
    /// `output_settings_touched`, kept so `config.save` preserves entries for
    /// unplugged heads and heads currently inside an unconfirmed revert window.
    pub saved_output_overlays: std::collections::BTreeMap<String, crate::settings::OutputOverlay>,
    /// Whether the configuration being applied is the config file's own,
    /// replayed.
    ///
    /// [`Self::apply_output_config`] goes through `output.configure` — which
    /// is the right thing, because the file and the socket should reach the
    /// hardware the same way — and that makes the two indistinguishable from
    /// inside the handler. They differ in exactly two places and this is what
    /// tells them apart: a replay must not count as somebody having an opinion
    /// (or the first reload would copy the whole file into the overlay), and a
    /// replay must not arm a revert (nobody is sitting in front of a
    /// confirmation dialog during startup, so the countdown would simply undo
    /// the file twelve seconds in).
    pub output_config_replay: bool,
    /// The monitors as they were before the change now on screen, held until
    /// somebody says they can see it.
    ///
    /// `None` is "nothing to undo". See
    /// [`ViewportState::arm_output_revert`] for why a monitor change is
    /// provisional at all.
    pub output_revert: Option<Vec<crate::output_management::HeadChange>>,
    /// The `output_settings_touched` set captured before the provisional change
    /// so reverting an unconfirmed change does not leave a previously untouched
    /// monitor marked as touched.
    pub output_revert_prior_touched: Option<std::collections::HashSet<String>>,
    /// Mirror topology captured alongside [`Self::output_revert`].
    ///
    /// `heads()` (and so the snapshot) never names a mirror sink — a sink has
    /// no rectangle of its own and is not a head — so nothing else records
    /// which sinks were mirroring what when the change was armed. Without
    /// this an unconfirmed mirror change cannot be undone: detaching the
    /// sink maps it back as an ordinary output and nothing ever puts it
    /// back behind its source. Set and cleared with `output_revert`.
    pub output_revert_mirrors: Option<std::collections::HashMap<String, String>>,
    /// One-shot deadline timer for reverting unconfirmed output changes.
    pub output_revert_timer: crate::timer::DeadlineTimer<Self>,
    /// One-shot deadline timer for the lock delay's black phase.
    pub lock_delay_timer: crate::timer::DeadlineTimer<Self>,
    /// Set by the idle deadline just before it asks for a lock, and by the
    /// `lock+blank` binding: that lock should leave the outputs blanked when
    /// the delay runs out, rather than turning them back on to show the
    /// locker. Consumed by `lock_session`; the other manual locks (the `lock`
    /// binding, lid, `session.lock`) leave it false and keep the old
    /// blank-then-show behaviour.
    pub lock_next_stays_blanked: bool,
    /// Whether the pending lock delay should leave the outputs blanked when it
    /// fires. Captured from `lock_next_stays_blanked` when the delay is armed.
    pub lock_delay_keep_blanked: bool,
    /// Debounce deadline timer for config file hot-reload.
    pub config_reload_timer: crate::timer::DeadlineTimer<Self>,
    /// Debounce deadline timer for shell asset hot-reload (`--watch-shell`).
    pub shell_reload_timer: crate::timer::DeadlineTimer<Self>,
    /// Policy governing auto-discovered user shell extensions.
    pub extensions_policy: crate::extensions::Policy,
    /// Root directories scanned for `<id>/extension.json` shell extensions.
    pub extensions_dirs: Vec<std::path::PathBuf>,
    /// Whether inotify changes inside `extensions_dirs` trigger live hot-reload.
    pub extensions_hot_reload: bool,
    /// Currently active discovered user shell extensions, sorted by `id`.
    pub shell_extensions: Vec<viewport_ipc::event::ShellExtension>,
    /// Monotonic counter bumped by explicit `extensions.reload` requests so a
    /// manual reload always issues a fresh cache-busting revision.
    pub extensions_reload_gen: u64,
    /// Debounce deadline timer for user shell extension hot-reload.
    pub extensions_reload_timer: crate::timer::DeadlineTimer<Self>,
    /// Calloop registration token for the active extensions inotify source so
    /// changing `extensions.dirs` on config reload can replace the watch cleanly.
    pub extensions_watch_token: Option<smithay::reexports::calloop::RegistrationToken>,
    /// When the barrier clock last released something, for the quiet
    /// stretch: the clock stops once a full [`Self::QUIET`] of wall time has
    /// passed here with nothing released. An instant rather than an
    /// `Instant` of ticks — the tick is armed at the fastest output's
    /// period, so a tick count would stop the clock after a quarter of a
    /// second on a 240 Hz desk. `None` until the first release, which the
    /// first empty round then stamps.
    pub barrier_quiet_since: Option<std::time::Instant>,
    /// Whether any surface has ever been seen holding fifo or commit-timing
    /// state, which is what makes [`Self::barriers_outstanding`] a constant
    /// answer from then on.
    ///
    /// The fifo and commit-timing requests are answered inside Smithay; this
    /// compositor runs no code when one arrives, so the only place the state
    /// can be noticed is the walk `barriers_outstanding` exists to avoid. Once
    /// it has ever been seen, the walk is skipped and the question is answered
    /// "yes" for the rest of the session — a monotonic flag rather than a
    /// count, because there is no moment where disarming is visible either.
    pub barrier_ever_armed: std::cell::Cell<bool>,
    /// The shell's workspaces, mirrored for `ext-workspace-v1`. Empty until
    /// the shell says otherwise, which is the truthful description of a
    /// desktop whose workspaces nobody has published.
    pub workspace_state: crate::workspace::WorkspaceState,
    /// Held because dropping it takes the global with it.
    pub _security_context_state: smithay::wayland::security_context::SecurityContextState,
    /// What a window says it looks like in a list. Held because dropping it
    /// takes the global with it.
    pub _xdg_toplevel_icon_manager: smithay::wayland::xdg_toplevel_icon::XdgToplevelIconManager,
    /// An X11 client asking for every key — a game, or a virtual machine.
    pub _xwayland_keyboard_grab_state:
        smithay::wayland::xwayland_keyboard_grab::XWaylandKeyboardGrabState,
    /// linux-dmabuf. Created without a global here: the formats a client may
    /// use are the renderer's, and there is no renderer until a backend has
    /// started. See `advertise_dmabuf`.
    pub dmabuf_state: smithay::wayland::dmabuf::DmabufState,
    /// The X11 window manager, once Xwayland has started. Absent until then,
    /// and absent for good if it could not be spawned.
    pub xwm: Option<smithay::xwayland::X11Wm>,
    /// What each selection offers, by target. Kept beyond the announcement
    /// itself because Xwayland may not have been running yet: see
    /// [`Self::announce_selection_to_xwayland`].
    pub(crate) selection_offers: crate::handlers::selection::Offers,
    /// The X display number, for DISPLAY.
    pub xdisplay: Option<u32>,
    /// How Xwayland says which wl_surface belongs to which X window.
    pub xwayland_shell_state: smithay::wayland::xwayland_shell::XWaylandShellState,
    /// zxdg_decoration_manager_v1. Held only so the global outlives the
    /// display; every decision it drives is in the handler.
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub xdg_decoration_state: smithay::wayland::shell::xdg::decoration::XdgDecorationState,
    pub kde_decoration_state: smithay::wayland::shell::kde::decoration::KdeDecorationState,
    pub shm_state: ShmState,
    // Kept alive rather than read: dropping the state withdraws the global.
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    pub seat: Seat<Self>,
}

/// What a capture is a picture of.
///
/// A view id rather than a window for the second one: a `Window` is a handle
/// into the `Space` that a remap invalidates, while the id is what the shell,
/// the screencast portal and the IPC all name the same thing by. Resolving it
/// late means a capture of a window that has closed fails rather than draws
/// something else.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureTarget {
    Output(Output),
    Window(u32),
}

/// The surfaces one window is drawn from, and the size they cover.
///
/// Generic over the renderer because `with_gpu!` compiles every render body
/// twice, once per backend.
type WindowElements<R> = (
    Vec<crate::render::SurfaceElement<R>>,
    smithay::utils::Size<i32, smithay::utils::Physical>,
);

/// One output's elements, held to that output's own rectangle, resized to the
/// scale the whole desk is being captured at, and moved to where that output
/// sits on it.
///
/// The rescale and the move are the pair smithay's own thumbnail helper
/// composes, in the same order: the rescale is about the element's own origin,
/// so the move has to happen after it or the offset would be scaled too.
///
/// The crop between them is what a real output gets from its framebuffer for
/// nothing. An output's element list is not bounded by that output — the shell
/// is one buffer spanning the whole layout, and every monitor's frame carries
/// the whole of it, offset so that its own part lands on screen. Drawing that
/// list into a framebuffer the size of one monitor throws the rest away; the
/// desk's framebuffer is the size of *all* of them, so nothing was thrown away
/// and the first monitor's copy of the shell covered every monitor after it.
/// What that looked like was a capture of two screens where the second showed
/// the desktop and its window frames with no windows in them: the frames are
/// the shell's, and the clients were behind a picture of the desktop.
type DeskElement<R> = smithay::backend::renderer::element::utils::RelocateRenderElement<
    smithay::backend::renderer::element::utils::CropRenderElement<
        smithay::backend::renderer::element::utils::RescaleRenderElement<
            crate::render::ScreenElement<R>,
        >,
    >,
>;

/// Every monitor's elements laid out side by side, and the size they cover.
type DeskElements<R> = (
    Vec<DeskElement<R>>,
    smithay::utils::Size<i32, smithay::utils::Physical>,
);

/// Whether a client is a native client rather than a sandboxed one.
///
/// A sandbox is asking the compositor to keep something from its own client,
/// and it must not be able to hand that same client a way around the sandbox:
/// input injection, data control, session locking, layer surfaces and capture
/// are all capabilities a sandboxed application has no way to be trusted with.
/// A client with no `security_context` — including the compositor's own shell
/// connection — is the unconfined side of the wall.
pub(crate) fn trusted_native(client: &smithay::reexports::wayland_server::Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_none_or(|data| data.security_context.is_none())
}

impl ViewportState {
    pub fn new(
        event_loop: &mut EventLoop<'static, Self>,
        display: Display<Self>,
        socket_path: Option<std::path::PathBuf>,
        cm_enabled: bool,
    ) -> anyhow::Result<Self> {
        let dh = display.handle();
        let loop_handle = event_loop.handle();

        let compositor_state = CompositorState::new::<Self>(&dh);
        let color_management =
            crate::color_management::ColorManagementState::new::<Self>(&dh, cm_enabled);
        let color_representation =
            crate::color_representation::ColorRepresentationState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new_with_capabilities::<Self>(
            &dh,
            [
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities::Fullscreen,
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities::Maximize,
            ],
        );
        let _xdg_dialog_state =
            smithay::wayland::shell::xdg::dialog::XdgDialogState::new::<Self>(&dh);
        let _system_bell_state =
            smithay::wayland::xdg_system_bell::XdgSystemBellState::new::<Self>(&dh);
        let _toplevel_tag_state =
            smithay::wayland::xdg_toplevel_tag::XdgToplevelTagManager::new::<Self>(&dh);
        let pointer_warp_state =
            smithay::wayland::pointer_warp::PointerWarpManager::new::<Self>(&dh);
        let layer_shell_state =
            smithay::wayland::shell::wlr_layer::WlrLayerShellState::new_with_filter::<Self, _>(
                &dh,
                trusted_native,
            );
        let screencopy_state = crate::screencopy::ScreencopyState::new::<Self>(&dh);
        let output_management_state =
            crate::output_management::OutputManagementState::new::<Self>(&dh);
        let gamma_state = crate::gamma::GammaControlState::new::<Self>(&dh);
        let output_power_state = crate::output_power::OutputPowerState::new::<Self>(&dh);
        let foreign_management_state =
            crate::foreign_toplevel::ForeignToplevelState::new::<Self>(&dh);
        // The standardised capture protocols. wlr-screencopy stays beside
        // them: grim and wf-recorder speak that one and nothing else, while a
        // current xdg-desktop-portal looks for these first.
        let image_capture_source_state =
            smithay::wayland::image_capture_source::ImageCaptureSourceState::new();
        let output_capture_source_state =
            smithay::wayland::image_capture_source::OutputCaptureSourceState::new_with_filter::<
                Self,
                _,
            >(&dh, trusted_native);
        // Windows as well as screens. The picker in a browser's "share your
        // screen" dialogue lists both, and a client that binds this manager
        // and finds nothing behind it has no way to offer the second.
        let toplevel_capture_source_state =
            smithay::wayland::image_capture_source::ToplevelCaptureSourceState::new_with_filter::<
                Self,
                _,
            >(&dh, trusted_native);
        let image_copy_capture_state =
            smithay::wayland::image_copy_capture::ImageCopyCaptureState::new_with_filter::<Self, _>(
                &dh,
                trusted_native,
            );
        // Input methods. Three protocols that only work together: the
        // application says where its text is going through text-input, the
        // input method reads that and sends back what was composed, and
        // virtual-keyboard is how an on-screen keyboard turns a tap into a key.
        //
        // Both inject input into whatever has focus, so they are for the
        // desktop's own input method and not for a sandboxed client: a
        // sandbox asking the compositor for a keyboard is asking to type
        // outside the box the user put it in.
        // Tearing, for a full-screen game that would rather have the newest
        // frame part-drawn than the previous one whole.
        let tearing_state = crate::tearing::TearingControlState::new::<Self>(&dh);
        // Drawing tablets. The manager is the global; the tablets themselves
        // are added to the seat as libinput reports them, because a client is
        // told about each device and there is no honest way to describe one
        // that is not plugged in.
        let tablet_state = smithay::wayland::tablet_manager::TabletManagerState::new::<Self>(&dh);
        // Touchpad gestures. A client that cannot see them has no way to tell
        // a two-finger scroll from a three-finger swipe, because everything
        // else it is sent is scroll.
        let pointer_gestures_state =
            smithay::wayland::pointer_gestures::PointerGesturesState::new::<Self>(&dh);
        // A client asking for the chords the compositor would otherwise take.
        // A virtual machine and a remote desktop both need Mod4 to reach the
        // session inside them rather than the one around it.
        let keyboard_shortcuts_inhibit_state =
            smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState::new::<Self>(
                &dh,
            );
        let text_input_state =
            smithay::wayland::text_input::TextInputManagerState::new::<Self>(&dh);
        let input_method_state = smithay::wayland::input_method::InputMethodManagerState::new::<
            Self,
            _,
        >(&dh, trusted_native);
        let virtual_keyboard_state =
            smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState::new::<Self, _>(
                &dh,
                trusted_native,
            );
        // A synthetic mouse for a test driver, a remote-control tool or
        // cua-driver's native-Wayland backend. Same trust rule as the virtual
        // keyboard above: a sandboxed client asking to drive the seat's pointer
        // is asking to act outside the box the user put it in, so the global is
        // never advertised to one.
        let virtual_pointer_state =
            smithay::wayland::virtual_pointer::VirtualPointerManagerState::new::<Self, _>(
                &dh,
                trusted_native,
            );
        // A client that names its cursor rather than drawing one. Without it a
        // GTK application shows the pointer it inherited from whatever it last
        // hovered, because it has no other way to ask for a text caret.
        let cursor_shape_state =
            smithay::wayland::cursor_shape::CursorShapeManagerState::new::<Self>(&dh);
        // What a surface is showing — video, a game — which is what a
        // compositor would decide tearing and refresh from.
        let content_type_state = smithay::wayland::content_type::ContentTypeState::new::<Self>(&dh);
        // A multiplier a client applies to its own surface. Smithay's surface
        // element reads it while building the render element, so honouring it
        // is the global and nothing else.
        let alpha_modifier_state =
            smithay::wayland::alpha_modifier::AlphaModifierState::new::<Self>(&dh);
        let primary_selection_state =
            smithay::wayland::selection::primary_selection::PrimarySelectionState::new::<Self>(&dh);
        let data_control_state =
            smithay::wayland::selection::wlr_data_control::DataControlState::new::<Self, _>(
                &dh,
                Some(&primary_selection_state),
                trusted_native,
            );
        // The newer clipboard-manager protocol beside the wlroots one. Both
        // do the same job and clients are moving between them: cliphist and
        // wl-clipboard bind whichever they find, and a session that publishes
        // only the old one loses the newer builds.
        let ext_data_control_state =
            smithay::wayland::selection::ext_data_control::DataControlState::new::<Self, _>(
                &dh,
                Some(&primary_selection_state),
                trusted_native,
            );
        let idle_inhibit_state =
            smithay::wayland::idle_inhibit::IdleInhibitManagerState::new::<Self>(&dh);
        let idle_notifier_state =
            smithay::wayland::idle_notify::IdleNotifierState::<Self>::new(&dh, loop_handle.clone());
        let viewporter_state = smithay::wayland::viewporter::ViewporterState::new::<Self>(&dh);
        // CLOCK_MONOTONIC: the same clock every timestamp in this compositor
        // uses, and the one a client compares against.
        let presentation_state = smithay::wayland::presentation::PresentationState::new::<Self>(
            &dh,
            smithay::reexports::rustix::time::ClockId::Monotonic as u32,
        );
        let single_pixel_state =
            smithay::wayland::single_pixel_buffer::SinglePixelBufferState::new::<Self>(&dh);
        let fractional_scale_state =
            smithay::wayland::fractional_scale::FractionalScaleManagerState::new::<Self>(&dh);
        let foreign_toplevel_state =
            smithay::wayland::foreign_toplevel_list::ForeignToplevelListState::new_with_filter::<
                Self,
            >(&dh, trusted_native);
        let pointer_constraints_state =
            smithay::wayland::pointer_constraints::PointerConstraintsState::new::<Self>(&dh);
        let relative_pointer_state =
            smithay::wayland::relative_pointer::RelativePointerManagerState::new::<Self>(&dh);
        let session_lock_state =
            smithay::wayland::session_lock::SessionLockManagerState::new::<Self, _>(
                &dh,
                // The lock covers every screen, and a sandboxed client must
                // not be able to put its surface over the session: the locker
                // is the desktop's own, not an application's.
                trusted_native,
            );
        let xdg_activation_state =
            smithay::wayland::xdg_activation::XdgActivationState::new::<Self>(&dh);
        let xdg_foreign_state = smithay::wayland::xdg_foreign::XdgForeignState::new::<Self>(&dh);
        // On, and VIEWPORT_FIFO=0 turns them off.
        //
        // These froze clients twice — taken out once (`c7c4433`), brought back
        // (`7a48b16`), and still freezing on 2026-07-30: one terminal on an
        // otherwise empty workspace stopped showing what was typed into it
        // until a second window appeared. Not a corner of the desktop, because
        // Mesa paces FIFO present mode with `wp_fifo_v1` — so it was every
        // client painting through Vulkan or EGL, which is most of them.
        //
        // Both causes are fixed rather than avoided: presentation feedback was
        // never sent to anybody because nothing recorded which screen a surface
        // was on, and fifo barriers were signalled where they lay instead of
        // being taken, in both halves of the double buffer. See
        // `released_frame_barriers` and `update_scanout_outputs`.
        //
        // The switch stays because it is what found this. One run with it off
        // separated "the pacing protocols" from "everything else" in a minute,
        // after a day of reading code that did not.
        let pacing = std::env::var("VIEWPORT_FIFO").as_deref() != Ok("0");
        // Separately, because the two are different protocols and a client
        // uses both: Mesa sets a fifo barrier *and* a commit-timing deadline
        // on the same frame. Turning them off together says the pacing
        // protocols are involved and stops there, which is where the last
        // bisect ran out of resolution.
        let timing = pacing && std::env::var("VIEWPORT_COMMIT_TIMING").as_deref() != Ok("0");
        let fifo_state = pacing.then(|| smithay::wayland::fifo::FifoManagerState::new::<Self>(&dh));
        let commit_timing_state = timing
            .then(|| smithay::wayland::commit_timing::CommitTimingManagerState::new::<Self>(&dh));
        let workspace_state = crate::workspace::WorkspaceState::new::<Self>(&dh);
        let security_context_state =
            smithay::wayland::security_context::SecurityContextState::new::<Self, _>(
                &dh,
                // A sandboxed client must not be able to hand out sandboxes of
                // its own: that is how a restriction gets laundered into none.
                |client| {
                    client
                        .get_data::<ClientState>()
                        .map(|data| data.security_context.is_none())
                        .unwrap_or(true)
                },
            );
        let xdg_toplevel_icon_manager =
            smithay::wayland::xdg_toplevel_icon::XdgToplevelIconManager::new::<Self>(&dh);
        let xwayland_keyboard_grab_state =
            smithay::wayland::xwayland_keyboard_grab::XWaylandKeyboardGrabState::new::<Self>(&dh);
        let dmabuf_state = smithay::wayland::dmabuf::DmabufState::new();
        let xwayland_shell_state =
            smithay::wayland::xwayland_shell::XWaylandShellState::new::<Self>(&dh);
        let xdg_decoration_state =
            smithay::wayland::shell::xdg::decoration::XdgDecorationState::new::<Self>(&dh);
        let kde_decoration_state = smithay::wayland::shell::kde::decoration::KdeDecorationState::new::<Self>(
            &dh,
            smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode::Server,
        );
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);

        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "viewport");
        seat.add_keyboard(Default::default(), 200, 25)?;
        seat.add_pointer();
        // A touchscreen. Added unconditionally, as the pointer and keyboard
        // are: the seat's capabilities are what a client checks before it
        // listens for anything, and a device appearing later cannot make a
        // client that has already decided start listening.
        seat.add_touch();

        // Have the compositor stand in for a real `zwp_input_method_v2`
        // client on this seat, permanently, for one reason only: without
        // *something* willing to be the seat's input method, this smithay
        // fork discards every `zwp_text_input_v3` request before
        // `active_text_input_id` is ever set, and with it discarded there is
        // no way to notice a client asking for text input at all — not to
        // type into it, which this compositor does through `inject_keysym`
        // instead (see the long comment on `Request::OskKey`), but even to
        // know a text field was focused so the on-screen keyboard can come up
        // on its own. Turning this on is what makes `sync_osk_wanted` in
        // `input.rs` see anything.
        //
        // Safe to leave on whether or not a real input method is also
        // running: `enter`/`leave` on a text-input already fire whenever
        // either `input_method.has_instance()` or this flag is true, so a
        // real IME binding later changes nothing a client can observe, and
        // nothing here ever calls `commit_string` on its own — the one method
        // this flag additionally unlocks — so there is no second writer for
        // a real input method to race.
        smithay::wayland::text_input::TextInputSeat::text_input(&seat)
            .set_compositor_input_method(true);

        let socket_name = Self::init_wayland_listener(display, event_loop)?;

        // The control socket is named after the Wayland display, so it has to
        // wait until the display exists.
        let path = socket_path.unwrap_or_else(|| Ipc::default_path(socket_name.to_str()));
        let ipc = Ipc::new(path, &loop_handle)?;

        Ok(Self {
            start_time: std::time::Instant::now(),
            socket_name,
            display_handle: dh,
            loop_signal: event_loop.get_signal(),
            loop_handle,

            space: Space::default(),
            popups: PopupManager::default(),
            views: Views::new(),
            focused: NO_VIEW,

            ipc,
            shell_announced: false,
            config: Config {
                layout: "tiling".to_owned(),
                layout_extensions: Vec::new(),
                widget_extensions: Vec::new(),
                wallpaper_extensions: Vec::new(),
                wallpaper_extension: None,
                wallpaper_options: None,
                output_wallpapers: Vec::new(),
                wallpaper_oled_guard: None,
                notification_extensions: Vec::new(),
                notification_extension: None,
                // Both true, as in src/main.c:69 — "the empty desktop explains
                // itself until told not to". These set no-logo and no-tutorial
                // on the document when false, and on a desktop with no windows
                // they are the only things there are to draw.
                logo: true,
                tutorial: true,
                // Dark unless a config file, an overlay or the chord says
                // otherwise, which is what `ViewportState::dark_mode` starts
                // on a few lines further down. The two are one setting and
                // this is the copy the shell is told about.
                dark_mode: true,
                game_mode: false,
                lock_transparent: false,
                // Filled in on the way out, from the keymap as it stands by
                // then: this struct is built before a config file has been
                // read and there is nothing yet to describe.
                binds: Vec::new(),
                bar: None,
                // Glass until a config file asks for a flat bar; see
                // `config::File::bar_blur`.
                bar_blur: true,
                rules: None,
                theme: None,
                gaps: None,
                border: None,
                cursor: None,
                opacity: None,
                // The shell's own stylesheet pace, until a config file says
                // otherwise.
                motion: None,
                // Off: a new window splits beside a group unless asked to
                // join it.
                group: None,
                // Nothing said about the clock, which is the shell deciding
                // for itself: the locale the engine runs under and the hour
                // that locale writes.
                clock: None,
                // No widgets: the default bar, until a config file adds some.
                bar_widgets: None,
                // Absent: the default module set until a config file overrides
                // the whole right side of the bar.
                bar_items: None,
                // Off the end of a monitor carries on to the next one, which
                // is what this has always done and what sway does.
                focus_crosses_outputs: true,
                // The tree of splits the shell has always built; a dynamic
                // mode is opt-in.
                tiling_mode: None,
                workspaces: Vec::new(),
                // No wallpaper but the shell's own, until a config file or a
                // flag says otherwise.
                background_terminal: false,
                // And no picture behind it either: the shell's gradient until
                // a config file, a flag or `config.wallpaper` names one.
                wallpaper: None,
                wallpaper_mode: None,
                // The same default OskMode::Auto is, spelled the way the
                // shell reads it back — see apply_config for where a config
                // file overrides both this and osk_mode together.
                osk: "auto".to_owned(),
                // The compositor draws the frames until a config file or
                // `config.decorations` says otherwise.
                decorations: None,
                // No layer policy until a config file or a runtime setter
                // states one.
                layer_rules: None,
                // The tray is claimed until a config file or a setter turns
                // it off.
                tray: None,
                // The compositor's own 25, until something says otherwise.
                clipboard_history: None,
                // Hicolor, until something names a theme.
                icon_theme: None,
                idle: None,
                lid: None,
                keyboard: None,
                input: None,
                notifications: None,
                magnify: None,
                extensions: None,
            },
            bar_items_config: None,
            layer_rules: crate::layer::Rules::default(),
            shell_url: None,
            output_config: std::collections::HashMap::new(),
            input_config: std::collections::HashMap::new(),
            output_memory: std::collections::HashMap::new(),
            output_mirrors: std::collections::HashMap::new(),
            output_globals: std::collections::HashMap::new(),
            output_configure_applied: std::collections::HashSet::new(),
            output_vrr: std::collections::HashMap::new(),
            output_vrr_effective: std::collections::HashMap::new(),
            output_vrr_wanted: std::collections::HashMap::new(),
            startup: None,
            session_env: Vec::new(),
            notifications: crate::notification::Notifications::default(),
            notification_history: crate::notification::History::default(),
            tray: crate::tray::Tray::default(),
            mpris: crate::mpris::Mpris::default(),
            ai_usage: crate::ai_usage::AiUsage::default(),
            power: crate::power::Power::default(),
            network: crate::network::Network::default(),
            bluetooth: crate::bluetooth::Bluetooth::default(),
            lid: crate::power::LidAction::default(),
            last_lid_closed: None,
            clipboard: crate::clipboard::Clipboard::default(),
            launcher_list: Vec::new(),
            launcher_generation: 0,
            launcher_scan: crate::launcher::Scanner::default(),
            // The tray's own default, which the first config load may replace.
            icon_theme: "hicolor".to_owned(),
            // On unless a file says otherwise: a desktop with no tray is a
            // desktop where several ordinary applications have nowhere to put
            // themselves, and nothing about that is discoverable.
            tray_enabled: true,
            appearance: crate::appearance::Appearance::default(),
            status: crate::status::Status::default(),
            idle: crate::idle::Idle::default(),
            idle_settings: crate::idle::Settings::default(),
            idle_dim: 1.0,
            shortcuts: Vec::new(),
            shortcuts_held: Vec::new(),
            shortcuts_to_announce: Vec::new(),
            pending_shortcuts: None,
            shortcuts_store: crate::shortcuts::Store::load(crate::shortcuts::Store::default_path()),
            shortcut_signals: crate::shortcuts::Signals::default(),
            screensaver: None,
            bus_inhibitors: crate::inhibit::Registry::default(),
            vt_switching: true,
            server_decorations: true,
            dark_mode: true,
            popups_drawn: std::collections::HashMap::new(),
            binding_mode: String::new(),
            adaptive_sync: false,
            fallback_url: None,
            // C's default (`src/main.c:54`). The deadline is on the first
            // painted frame, not on the load event.
            load_timeout_ms: 5000,
            watchdog: crate::watchdog::Watchdog::new(),
            logo_held: false,
            overview: false,
            active_output: None,
            udev: None,
            headless: None,
            suppressed_keys: Vec::new(),
            deferred_bindings: Vec::new(),
            current_input_device: None,
            anr_enabled: true,
            anr_pending: std::collections::HashMap::new(),
            anr_flagged: std::collections::HashMap::new(),
            fades: crate::fade::FadeTracker::default(),
            fade_snapshot: crate::fade::FadeSnapshot::default(),
            input_bookkeeping: crate::input::InputBookkeeping::default(),
            long_press_pending: std::collections::HashMap::new(),
            repeating_held: std::collections::HashMap::new(),
            long_press_timers: std::collections::HashMap::new(),
            repeat_timers: std::collections::HashMap::new(),
            pending_click: std::collections::HashMap::new(),
            drag_threshold: 5.0,
            bindings: crate::binding::defaults(
                &std::env::var("VIEWPORT_TERMINAL").unwrap_or_else(|_| "foot".to_owned()),
                std::env::var("VIEWPORT_MENU").ok().as_deref(),
                // The starting keymap, before a config file has been read. The
                // layout it is built for is the one `self.config.layout` also
                // starts at; reload_bindings() rebuilds it against whatever the
                // file turned out to say.
                "tiling",
            ),
            gestures: Vec::new(),
            live_gestures: Vec::new(),
            gesture: None,
            hold_arm: None,
            hold_drag_ms: crate::input::HOLD_DRAG_DEFAULT_MS,
            pending_gesture: None,
            #[cfg(feature = "wpe")]
            shell_ping: None,
            capture: None,
            shell_backend: crate::shell_backend::ShellBackend::default_for_build(),
            shell_backend_from_flag: false,
            shell_clients: Vec::new(),
            pending_shells: Vec::new(),
            next_shell_id: 0,
            shell_url_spans: false,
            dispatch_origin: (0, 0).into(),
            dispatch_client: 0,
            background_terminals: Vec::new(),
            background_command: None,
            background_backend_warned: false,
            background_focused: None,
            focus_before_background: None,
            terminal: std::env::var("VIEWPORT_TERMINAL").unwrap_or_else(|_| "foot".to_owned()),
            shell_shm_warned: false,
            #[cfg(feature = "wpe")]
            shells: Vec::new(),
            #[cfg(feature = "wpe")]
            shell_renderer: None,
            #[cfg(feature = "wpe")]
            shell_allocator: None,
            #[cfg(feature = "wpe")]
            shell_copy_refused: false,
            shell_frames: 0,
            shell_desktop_frames: 0,
            shell_rate_mark: None,
            shell_rate_verbose: std::env::var_os("VIEWPORT_SHELL_RATE").is_some(),
            shell_pacing: ShellPacing::default(),
            shell_overlays: frame_barriers::ShellOverlays::default(),

            cursor_status: smithay::input::pointer::CursorImageStatus::default_named(),
            tablet_cursor_status: None,
            cursor_theme: crate::cursor::Theme::new(),
            cursor_warned: false,
            cursor_hide: crate::cursor::Hide::default(),
            magnifier: crate::magnify::Magnifier::default(),
            cursor_hide_armed: false,
            cursor_hide_timer: crate::timer::DeadlineTimer::new(
                "cursor hide",
                Self::cursor_hide_tick,
            ),
            cursor_frame_timer: crate::timer::DeadlineTimer::new(
                "cursor frame",
                Self::cursor_frame_tick,
            ),
            follow_mouse_pos: None,
            follow_mouse: false,
            follow_mouse_threshold: 0.0,
            follow_mouse_shrink: 0.0,
            no_warps: false,
            warp_on_change_workspace: 0,
            pending_workspace_warp: false,
            closing_views: Vec::new(),
            ghosts: Vec::new(),
            fade_timer: crate::timer::DeadlineTimer::new("fade pacing", Self::fade_tick),
            fade_watch: false,
            last_layout: None,
            needs_render: false,
            dirty_outputs: std::collections::HashSet::new(),
            undrawn_pending: false,
            see_through_pending: false,
            needs_restack: false,
            needs_colour_notify: false,
            foreign_outputs_dirty: Vec::new(),
            configure_batch_depth: 0,
            pending_configure_views: Vec::new(),

            color_management,
            color_representation,
            background_effect_state: None,
            compositor_state,
            xdg_shell_state,
            _xdg_dialog_state,
            _system_bell_state,
            _toplevel_tag_state,
            pointer_warp_state,
            layer_shell_state,
            screencopy_state,
            tearing_state,
            _tablet_state: tablet_state,
            _pointer_gestures_state: pointer_gestures_state,
            keyboard_shortcuts_inhibit_state,
            shortcut_inhibitors: Vec::new(),
            _text_input_state: text_input_state,
            _input_method_state: input_method_state,
            _virtual_keyboard_state: virtual_keyboard_state,
            _virtual_pointer_state: virtual_pointer_state,
            virtual_keyboard_keymaps: std::collections::HashSet::new(),
            osk_wanted: false,
            osk_mode: crate::config::OskMode::Auto,
            xwayland_scale: crate::config::XwaylandScale::Off,
            osk_touch_seen: false,
            gamma_state,
            output_power_state,
            pipewire: None,
            casts: Vec::new(),
            eis: crate::libei::Connections::default(),
            input_capture_shared: crate::input_capture::Shared::default(),
            input_capture_signals: crate::input_capture::Signals::default(),
            input_capture_connections: crate::input_capture::Connections::default(),
            keyboard_config: crate::config::KeyboardConfig::default(),
            pointer_drag: None,
            pointer_refresh_pending: false,
            pointer_on_shell: false,
            shell_grabbed_buttons: Vec::new(),
            picker: None,
            next_pick: 1,
            pending_shares: Vec::new(),
            next_share: 1,
            foreign_management_state,
            image_capture_source_state,
            output_capture_source_state,
            toplevel_capture_source_state,
            image_copy_capture_state,
            capture_sessions: Vec::new(),
            capture_sources: Vec::new(),
            capture_gpu: None,
            pending_capture_frames: Vec::new(),
            carried_acquire_points: std::collections::HashMap::new(),
            capture_retry_armed: false,
            syncobj_state: None,
            gamma_ramps: std::collections::HashMap::new(),
            gamma_vcgt: std::collections::HashMap::new(),
            cm_enabled,
            cm_auto_hdr: 1,
            auto_hdr: std::collections::HashMap::new(),
            auto_hdr_pending: false,
            auto_hdr_retries: 0,
            cm_sdr_eotf: viewport_vulkan::color::SdrEotf::Srgb,
            icc_cubes: std::collections::HashMap::new(),
            next_icc_cube_token: 1,
            next_icc_bake_generation: 1,
            icc_loaded: std::collections::HashMap::new(),
            icc_bakes: std::collections::HashMap::new(),
            icc_bake_sender: None,
            _cursor_shape_state: cursor_shape_state,
            _content_type_state: content_type_state,
            _alpha_modifier_state: alpha_modifier_state,
            output_management_state,
            pending_copies: Vec::new(),
            pending_screenshots: Vec::new(),
            screenshot_temps: capture::ScreenshotTemps::new(),
            dead_buffers: Vec::new(),
            capture_scratch: Vec::new(),
            primary_selection_state,
            data_control_state,
            ext_data_control_state,
            idle_inhibit_state,
            idle_notifier_state,
            idle_inhibitors: Vec::new(),
            viewporter_state,
            presentation_state,
            single_pixel_state,
            fractional_scale_state,
            foreign_toplevel_state,
            pointer_constraints_state,
            cursor_position_hint: None,
            remembered_confinement: None,
            cursor_position_hints: 0,
            user_action_serials: Vec::new(),
            pointer_motions: 0,
            pointer_capture: None,
            relative_pointer_state,
            session_lock_state,
            locked: false,
            lock_owned_by_shell: false,
            accepted_lock: None,
            locked_at: None,
            lock_warned: false,
            lock_surfaces: std::collections::HashMap::new(),
            lock_mode: crate::lock::Mode::BuiltIn,
            lock_generation: 0,
            lock_shell_drawn: None,
            lock_attempt: None,
            authenticator: crate::lock::Authenticator::default(),
            xdg_activation_state,
            xdg_foreign_state,
            workspace_state,
            fifo_state,
            commit_timing_state,
            barrier_tick: false,
            frame_clock: false,
            frame_pending: false,
            cast_due: None,
            frame_timer: crate::timer::DeadlineTimer::new("frame clock", Self::frame_tick),
            barrier_timer: crate::timer::DeadlineTimer::new("barrier tick", Self::release_barriers),
            cast_timer: crate::timer::DeadlineTimer::new("screen share", Self::cast_tick),
            gpu_timer: crate::timer::DeadlineTimer::new("gpu watchdog", Self::gpu_tick),
            gpu_watch: false,
            auto_hdr_timer: crate::timer::DeadlineTimer::new(
                "auto-hdr retry",
                Self::auto_hdr_retry_tick,
            ),
            auto_hdr_watch: false,
            config_file_path: None,
            settings_touched: std::collections::HashSet::new(),
            input_settings_touched: std::collections::HashSet::new(),
            output_settings_touched: std::collections::HashSet::new(),
            saved_output_overlays: std::collections::BTreeMap::new(),
            output_config_replay: false,
            output_revert: None,
            output_revert_prior_touched: None,
            output_revert_mirrors: None,
            output_revert_timer: crate::timer::DeadlineTimer::new(
                "output revert",
                Self::output_revert_tick,
            ),
            lock_delay_timer: crate::timer::DeadlineTimer::new("lock delay", Self::lock_delay_tick),
            lock_next_stays_blanked: false,
            lock_delay_keep_blanked: false,
            config_reload_timer: crate::timer::DeadlineTimer::new(
                "config watch",
                Self::config_file_settled,
            ),
            shell_reload_timer: crate::timer::DeadlineTimer::new(
                "shell watch",
                Self::shell_assets_settled,
            ),
            extensions_policy: crate::extensions::Policy::default(),
            extensions_dirs: crate::extensions::default_dirs(),
            extensions_hot_reload: true,
            shell_extensions: Vec::new(),
            extensions_reload_gen: 0,
            extensions_reload_timer: crate::timer::DeadlineTimer::new(
                "extensions watch",
                Self::extensions_settled,
            ),
            extensions_watch_token: None,
            barrier_quiet_since: None,
            barrier_ever_armed: std::cell::Cell::new(false),
            _security_context_state: security_context_state,
            _xdg_toplevel_icon_manager: xdg_toplevel_icon_manager,
            _xwayland_keyboard_grab_state: xwayland_keyboard_grab_state,
            dmabuf_state,
            xwm: None,
            selection_offers: Default::default(),
            xdisplay: None,
            xwayland_shell_state,
            xdg_decoration_state,
            kde_decoration_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            seat,
        })
    }

    /// Remember the keys already persisted in `settings.json` so a later
    /// `config.save` keeps them alongside new runtime changes without copying
    /// untouched keys from `config.json`.
    pub fn seed_settings_touched(&mut self, overlay: &crate::settings::Overlay) {
        self.settings_touched.extend(overlay.touched_keys());
        self.input_settings_touched.extend(overlay.touched_inputs());
        self.output_settings_touched
            .extend(overlay.touched_outputs());
        self.saved_output_overlays
            .extend(overlay.outputs.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    /// Replace the touched sets with what a freshly reloaded `settings.json`
    /// contains.
    pub fn reset_settings_touched(&mut self, overlay: &crate::settings::Overlay) {
        self.clear_settings_touched();
        self.seed_settings_touched(overlay);
    }

    /// Clear all touched-setting sets (used when `config.json` reloads with no
    /// `settings.json` overlay present).
    pub fn clear_settings_touched(&mut self) {
        self.settings_touched.clear();
        self.input_settings_touched.clear();
        self.output_settings_touched.clear();
        self.saved_output_overlays.clear();
    }

    /// Build the [`crate::settings::OutputOverlay`] snapshot for a live output.
    pub fn output_overlay_for(&self, output: &Output) -> crate::settings::OutputOverlay {
        let name = output.name();
        let mode = output.current_mode().map(|mode| {
            // Hertz, because that is what `config::parse_mode` reads and what
            // a person writes; the kernel counts in millihertz and the third
            // decimal is load-bearing — 143.998 is a real refresh rate and
            // rounding it to 144 is a mode the connector does not have.
            format!(
                "{}x{}@{}",
                mode.size.w,
                mode.size.h,
                f64::from(mode.refresh) / 1000.0
            )
        });
        // Through serde rather than a match of its own: the strings are
        // `Transform`'s `#[serde(rename)]`s, the shell compares against them
        // literally, and a second table here is a second thing to keep in
        // step with the first.
        let transform = serde_json::to_value(crate::apply::from_smithay_transform(
            output.current_transform(),
        ))
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned));
        let position = self
            .space
            .output_geometry(&self.mirror_source(output))
            .map(|geometry| geometry.loc)
            .or_else(|| {
                self.output_memory
                    .get(&name)
                    .map(|saved| (saved.x, saved.y).into())
            })
            .unwrap_or_default();
        crate::settings::OutputOverlay {
            enabled: Some(self.output_is_enabled(output)),
            mode,
            scale: Some(output.current_scale().fractional_scale()),
            transform,
            x: Some(position.x),
            y: Some(position.y),
            // Some("") rather than None: absent means "leave what the
            // file said", so a mirror the panel detached would come back
            // on the next start. The empty string is how the request and
            // the config file spell "not mirrored".
            mirror: Some(self.output_mirrors.get(&name).cloned().unwrap_or_default()),
            vrr: Some(self.configured_vrr(&name)),
        }
    }

    /// Bind the Wayland socket and start listening on it.
    ///
    /// Every failure here is fatal — a compositor with no socket is a
    /// compositor no client can reach — but fatal is not the same as a panic.
    /// The socket is the first thing that touches the outside world, so it is
    /// where a session that is not set up properly shows itself, and the
    /// commonest of those is worth naming rather than unwrapping.
    fn init_wayland_listener(
        display: Display<Self>,
        event_loop: &mut EventLoop<'static, Self>,
    ) -> anyhow::Result<OsString> {
        let listening_socket = ListeningSocketSource::new_auto().map_err(|e| {
            // The socket lives in XDG_RUNTIME_DIR, so without one there is
            // nowhere to put it. A login session sets this; a compositor
            // started by hand, from a bare `su`, or inside a container often
            // has no session behind it and inherits nothing.
            if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|dir| dir.is_empty()) {
                anyhow::anyhow!(
                    "XDG_RUNTIME_DIR is not set, so there is nowhere to put the \
                     Wayland socket.\n\
                     It is normally set for you by the login session. If you are \
                     starting the compositor by hand — from a bare `su`, a cron \
                     job, or a container — point it at a private writable \
                     directory you own, conventionally /run/user/$(id -u):\n\
                     \n    export XDG_RUNTIME_DIR=/run/user/$(id -u)"
                )
            } else {
                anyhow::Error::from(e).context(
                    "could not bind a Wayland socket. Every name from wayland-1 to \
                     wayland-32 is taken, or XDG_RUNTIME_DIR is not writable",
                )
            }
        })?;

        let socket_name = listening_socket.socket_name().to_os_string();
        let loop_handle = event_loop.handle();

        loop_handle
            .insert_source(listening_socket, move |client_stream, _, state| {
                if let Err(e) = state
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                {
                    // One client that could not be taken on. It is the only
                    // thing affected, and the desktop around it carries on —
                    // which is not true if this unwinds through the event loop.
                    tracing::error!("could not accept a client connection: {e}");
                }
            })
            .map_err(|e| anyhow::anyhow!("listening for Wayland clients: {e}"))?;

        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // Timed, when the counters are on: this is every request
                    // every client sends, parsed and handed to a handler, and
                    // it is the one part of a loop turn that is ours to
                    // measure. What is left after it is calloop waking up.
                    let started = state
                        .udev
                        .as_ref()
                        .and_then(|udev| udev.frame_log.as_ref())
                        .map(|_| std::time::Instant::now());

                    // Safety: the display is not dropped here.
                    //
                    // An error is one turn of dispatch that went wrong, and
                    // the desktop around it carries on — as it does for a
                    // client that could not be accepted just above. Unwinding
                    // through the event loop here would take every other
                    // client with it.
                    let messages = match unsafe { display.get_mut().dispatch_clients(state) } {
                        Ok(messages) => messages,
                        Err(e) => {
                            tracing::error!("dispatching Wayland clients: {e}");
                            return Ok(PostAction::Continue);
                        }
                    };

                    if let Some(started) = started {
                        let spent = started.elapsed().as_nanos() as u64;
                        if let Some(log) =
                            state.udev.as_mut().and_then(|udev| udev.frame_log.as_mut())
                        {
                            state_dispatches(log, spent, messages as u64);
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("dispatching Wayland clients: {e}"))?;

        Ok(socket_name)
    }
}

impl ViewportState {
    /// Whether the focused client has asked for the compositor's own chords.
    ///
    /// A virtual machine and a remote desktop both need Mod4 to reach the
    /// session inside them rather than the one around it. The inhibitor is per
    /// surface, so this is only true while that surface holds the keyboard —
    /// the chords come back the moment focus leaves it.
    pub fn shortcuts_inhibited(&self) -> bool {
        use smithay::utils::IsAlive as _;

        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let Some(focus) = keyboard.current_focus() else {
            return false;
        };
        self.shortcut_inhibitors.iter().any(|inhibitor| {
            inhibitor.wl_surface().alive()
                && focus.is_surface(inhibitor.wl_surface())
                && inhibitor.is_active()
        })
    }

    /// What a client may allocate a capture buffer as.
    ///
    /// `None` on the nested backend: there is no DRM node of this
    /// compositor's to name, and a client cannot allocate against one it
    /// cannot open.
    pub fn capture_dmabuf_constraints(
        &self,
    ) -> Option<smithay::wayland::image_copy_capture::DmabufConstraints> {
        use smithay::backend::allocator::Fourcc;

        let (node, formats_in) = self.capture_gpu.as_ref()?;
        let node = *node;

        let mut formats: std::collections::HashMap<Fourcc, Vec<_>> =
            std::collections::HashMap::new();
        for format in formats_in {
            // The two a capture is ever asked for. Offering everything the
            // renderer can import would have a client allocate a format the
            // compositor cannot then draw into.
            if !matches!(format.code, Fourcc::Xrgb8888 | Fourcc::Argb8888) {
                continue;
            }
            formats
                .entry(format.code)
                .or_default()
                .push(format.modifier);
        }
        if formats.is_empty() {
            return None;
        }
        Some(smithay::wayland::image_copy_capture::DmabufConstraints {
            node,
            formats: formats.into_iter().collect(),
        })
    }

    /// Whether this output's frames may tear.
    ///
    /// Only when one window covers the whole of it and that window's client
    /// asked. A torn flip tears the screen, not a window: a game asking for it
    /// while a terminal and a bar share the monitor would tear those too, and
    /// neither asked. The shell's own buffer is behind a covering window and
    /// never visible, so it does not count against this.
    pub fn output_wants_tearing(&self, output: &Output) -> bool {
        use smithay::wayland::seat::WaylandFocus as _;

        if self.locked || self.overview {
            return false;
        }
        // Nothing has asked, so nothing can be granted. Checked before the
        // output geometry and the layer map because this runs every frame and
        // the answer is almost always no. A window rule can ask too, which is
        // why the view list is part of the question.
        if !self.tearing_state.any_wants_tearing()
            && !self.views.iter().any(|view| view.rule_tearing)
        {
            return false;
        }
        let Some(area) = self.space.output_geometry(output) else {
            return false;
        };
        // Anything layered on this output — a bar, a launcher — is drawn over
        // the window and would tear with it.
        if smithay::desktop::layer_map_for_output(output)
            .layers()
            .next()
            .is_some()
        {
            return false;
        }

        let mut covering = None;
        for window in self.space.elements() {
            let Some(geometry) = self.space.element_geometry(window) else {
                continue;
            };
            if !area.overlaps(geometry) {
                continue;
            }
            // A second window on the same output: whatever the first asked
            // for, the second did not.
            if covering.is_some() {
                return false;
            }
            if !geometry.contains_rect(area) {
                return false;
            }
            covering = Some(window);
        }

        let Some(covering) = covering else {
            return false;
        };
        // A rule is enough on its own: it is the shell saying the user asked
        // for this window, where `wp-tearing-control-v1` is the client asking.
        if self
            .views
            .iter()
            .any(|view| view.window == *covering && view.rule_tearing)
        {
            return true;
        }
        covering
            .wl_surface()
            .map(|surface| surface.into_owned())
            .map(|surface| self.tearing_state.wants_tearing(&surface))
            .unwrap_or(false)
    }

    /// Turn one monitor's backlight off, or on again.
    ///
    /// DPMS rather than removing the output: a monitor that is asleep is still
    /// where it was, so windows stay on it and come back when it wakes. That
    /// is the difference between this and disabling an output through
    /// wlr-output-management, which takes it out of the layout.
    pub fn set_output_power(&mut self, output: &Output, on: bool) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        // Found by identity: a head that is being removed has no surface left,
        // so a request still in flight for it commits nothing and announces
        // nothing rather than switching the replacement (or a name) that is
        // no longer this monitor.
        let Some(surface) = udev
            .surfaces_mut()
            .find(|surface| surface.output == *output)
        else {
            return;
        };
        let step = crate::output_power::power_step(surface.powered, on);
        if !step.commits() {
            // The head is already where the request wants it. Committing again
            // would reset buffers and announce a mode the watcher already has.
            return;
        }
        surface.powered = on;
        surface.pending = false;

        if step.turns_on() {
            // Everything that was on screen went with the blanking and the
            // damage history does not know it.
            surface.drm_output.reset_buffers();
            self.needs_render = true;
        } else {
            if let Err(e) = surface
                .drm_output
                .with_compositor(|compositor| compositor.clear())
            {
                tracing::warn!("could not turn {} off: {e}", output.name());
            }
            // The backend returns before drawing a blanked output, so the
            // service passes that answer queued captures never run for this
            // one. Fail what is waiting now rather than leaving clients
            // holding their buffers — and the capture pool pinned — until the
            // monitor wakes, which for one nobody turns back on is for the
            // session.
            self.drop_pending_copies_for(output);
            self.drop_pending_capture_frames_for(output);
            self.drop_pending_screenshots_for(output);
        }
        tracing::info!("{}: {}", output.name(), if on { "on" } else { "off" });

        let on = self.output_powered(output);
        self.output_power_state.changed(output, on);
    }

    /// Whether a monitor's backlight is on.
    pub fn output_powered(&self, output: &Output) -> bool {
        self.udev
            .as_ref()
            .and_then(|udev| {
                udev.surfaces()
                    .find(|surface| surface.output == *output)
                    .map(|surface| {
                        crate::output_power::effective_output_power(surface.powered, udev.blanked)
                    })
            })
            // Nested and headless have nothing to turn off, and saying a
            // monitor is on is the truthful answer for a window.
            .unwrap_or(true)
    }

    /// Drop the images the renderers cached for buffers their clients have
    /// destroyed.
    ///
    /// See `dead_buffers` for why this is a queue and why nothing else would
    /// ever clear it. Only the Vulkan renderer keeps a cache keyed by the
    /// buffer: the GLES one hangs its shm textures off the surface, which
    /// Smithay drops when the surface goes.
    pub fn forget_dead_buffers(&mut self) {
        if self.dead_buffers.is_empty() {
            return;
        }
        let Some(mut udev) = self.udev.take() else {
            // Nested and headless draw with GLES, which caches nothing by
            // buffer — so there is nothing to forget and no reason to keep the
            // queue.
            self.dead_buffers.clear();
            return;
        };
        // A renderer that is out on loan cannot be told anything. The queue
        // keeps until the next turn of the loop, by which time it is back.
        if udev
            .devices
            .iter()
            .any(|device| matches!(device.renderer, crate::udev::Gpu::Placeholder))
        {
            self.udev = Some(udev);
            return;
        }
        for device in &mut udev.devices {
            if let crate::udev::Gpu::Vulkan(renderer) = &mut device.renderer {
                for buffer in &self.dead_buffers {
                    renderer.forget_shm_buffer(buffer);
                }
            }
        }
        tracing::trace!("forgot {} destroyed buffer(s)", self.dead_buffers.len());
        self.dead_buffers.clear();
        self.udev = Some(udev);
    }

    /// A buffer to composite a capture into, reused if one of the same shape
    /// is already in hand.
    ///
    /// Taken out rather than borrowed, so the caller can bind it — and handed
    /// back with `keep_capture_target` once the pixels are out of it. A path
    /// that fails in between simply drops it, which is what every capture used
    /// to do with every buffer it made.
    fn take_capture_target<R, B>(
        &mut self,
        renderer: &mut R,
        format: smithay::backend::allocator::Fourcc,
        size: smithay::utils::Size<i32, smithay::utils::Buffer>,
    ) -> Result<B, capture::CaptureError>
    where
        R: Offscreen<B>,
        B: 'static,
    {
        if let Some(buffer) = take_scratch(&mut self.capture_scratch, format, size) {
            return Ok(buffer);
        }
        renderer.create_buffer(format, size).map_err(|e| {
            capture::CaptureError::Backend(format!("allocating a capture target: {e}"))
        })
    }

    /// Keep a capture's buffer for the next one of the same shape.
    fn keep_capture_target<B>(
        &mut self,
        format: smithay::backend::allocator::Fourcc,
        size: smithay::utils::Size<i32, smithay::utils::Buffer>,
        buffer: B,
    ) where
        B: 'static,
    {
        keep_scratch(&mut self.capture_scratch, format, size, buffer);
    }

    /// Let the capture buffers go once nothing is being captured.
    ///
    /// Called once a turn of the event loop, which is where a share that has
    /// just stopped is noticed. Holding them for a desktop nobody is recording
    /// is several screens of VRAM for nothing.
    pub fn release_capture_scratch(&mut self) {
        if self.capture_scratch.is_empty() {
            return;
        }
        // A cast whose consumer went away stays in `casts` until the
        // front-end closes the session rather than being dropped here, so
        // `casts.is_empty()` was not the question: nothing streaming is. Such
        // a cast asks `wants_frame` for nothing, and holding a screen's worth
        // of VRAM for a picture nobody is watching is what this release
        // exists to stop. A share that resumes allocates on its next frame.
        let nothing_streaming = !self.casts.iter().any(|cast| cast.stream.is_streaming());
        if nothing_streaming
            && self.pending_copies.is_empty()
            && self.pending_capture_frames.is_empty()
        {
            self.capture_scratch.clear();
        }
    }
}

impl ViewportState {
    /// Load the fallback page if the shell has not painted in time.
    ///
    /// The deadline is on the first *painted frame*, not on the load event
    /// (`src/web.c:100`). A page that loads and then stalls, or one whose
    /// script throws before it renders, leaves the user staring at a blank
    /// screen — and both are invisible to a load-failed signal.
    #[cfg(feature = "wpe")]
    pub fn check_shell_loaded(&mut self) {
        if self.shell_frames > 0 || self.shells.is_empty() {
            return;
        }
        let url = self
            .fallback_url
            .clone()
            .unwrap_or_else(|| shipped_asset("fallback.html"));
        tracing::error!(
            "the shell painted nothing within {}ms; loading {url}",
            self.load_timeout_ms
        );
        // Every page, because the deadline is on the session painting at all:
        // if nothing has, none of them is showing anything to lose.
        for page in &self.shells {
            // Fire and forget: the load happens on the web thread, so there is
            // no error to catch here. One that fails says so in the log from
            // there.
            page.engine.load(&url);
        }
    }

    /// Watch for the shell failing to give the windows it was told about a
    /// rectangle.
    ///
    /// Called when a window maps, and again after a page is reloaded: the two
    /// moments the set of windows the shell owes a rectangle changes. There is
    /// one clock for the session, so arming again replaces the pending deadline
    /// rather than adding a second one — a queued timer cannot be taken back
    /// out of the loop, so the replaced one finds itself stale and does
    /// nothing. See `crate::watchdog::Watchdog`.
    pub fn arm_watchdog(&mut self) {
        let waiting: Vec<u32> = self
            .views
            .iter()
            .filter(|view| crate::watchdog::owed(view.mapped, view.visible, view.placed))
            .map(|view| view.id)
            .collect();
        let Some(deadline) = self.watchdog.arm(waiting) else {
            // Nothing owed — the page has placed everything, or the session is
            // going away — so there is nothing to rescue and nothing to time.
            return;
        };
        let timer =
            smithay::reexports::calloop::timer::Timer::from_duration(crate::watchdog::TIMEOUT);
        if let Err(e) = self
            .loop_handle
            .insert_source(timer, move |_, _, state: &mut Self| {
                state.watchdog_fire(deadline);
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            })
        {
            tracing::warn!("could not arm the layout watchdog: {e}");
        }
    }

    /// Stop the placement watchdog for good: the session is going away.
    ///
    /// Called from `main` before the shell processes are stopped. A deadline
    /// that expired on the way out would reconfigure clients and ask a shell
    /// for a layout while that shell is being torn down — and a quit is
    /// allowed to take longer than the timeout without that counting against
    /// a session that is merely slow to leave.
    pub fn disarm_watchdog(&mut self) {
        self.watchdog.shutdown();
    }

    /// Lay out the windows the shell never placed, because it has not answered.
    ///
    /// Only reached when the deadline armed by [`Self::arm_watchdog`] comes
    /// due while its arming is still the live one. Only the windows it was
    /// waiting on are laid out: a window the shell has placed keeps its
    /// rectangle even when a window beside it is slow, and everything laid out
    /// here is marked as placed, so the watchdog does not fire again for the
    /// same windows — the moment a real `view.layout` arrives it overrides
    /// this.
    ///
    /// A locked session draws none of it, so the deadline is armed again
    /// instead of being spent; see the note on the first branch.
    pub fn watchdog_fire(&mut self, deadline: u64) {
        // Behind a lock screen nothing but the lock surface is drawn, so a
        // rescue laid out now is a screen nobody can see. It is also the one
        // early return that cannot simply drop the deadline: the arming is
        // one-shot, and the shell is exactly as broken after the unlock as it
        // was before it — so taking it here would leave a window that mapped
        // into the lock unplaced for good, until another window happened to
        // map. Arm again instead and let the deadline that comes due after the
        // `arm_watchdog` re-derives what is still owed, so a shell that placed
        // everything behind the lock leaves no timer running at all. Only the
        // live arming may re-arm here: a queued timer cannot be taken back,
        // so a superseded one still fires, and letting it re-arm would bump
        // the epoch over the live deadline and push the post-unlock rescue
        // out by a full timeout per stale fire. A stale fire behind the lock
        // has nothing to say, exactly as it would unlocked.
        if self.locked {
            if self.watchdog.is_live(deadline) {
                self.arm_watchdog();
            }
            return;
        }
        let Some(waiting) = self.watchdog.fire(deadline) else {
            // Stale, already fired, or superseded by the quit. A deadline that
            // is not the live arming has nothing to say about this desktop.
            return;
        };
        let ids: Vec<u32> = self
            .views
            .iter()
            .filter(|view| waiting.contains(&view.id))
            .filter(|view| crate::watchdog::owed(view.mapped, view.visible, view.placed))
            .map(|view| view.id)
            .collect();
        // Answered after all: a shell that is merely slow costs nothing.
        if ids.is_empty() {
            return;
        }

        tracing::error!(
            "the shell did not place {ids:?} within {}ms; falling back to a \
             built-in layout. The shell is broken or unreachable.",
            crate::watchdog::TIMEOUT.as_millis()
        );

        let layout = self.layout_size();
        let origin = (layout.loc.x, layout.loc.y);

        for placed in
            crate::watchdog::columns(&ids, (origin.0, origin.1, layout.size.w, layout.size.h))
        {
            // Through the ordinary layout path, so a window ends up configured
            // and mapped exactly as the shell would have done it.
            crate::apply::apply(
                self,
                viewport_ipc::Request::ViewLayout(viewport_ipc::request::ViewLayout {
                    id: placed.id,
                    box_: viewport_ipc::geometry::PartialBox {
                        x: Some(placed.x),
                        y: Some(placed.y),
                        width: Some(placed.width),
                        height: Some(placed.height),
                    },
                    // No clip and no frame: both describe what the shell drew,
                    // and there is no shell answering.
                    clip: None,
                    frame: None,
                    scale: None,
                    floating: false,
                    // Rounded like any other window. The rescue layout draws
                    // no frame of its own, but the corner comes from the
                    // config and a broken shell is no reason to change it.
                    square: false,
                }),
            );
        }

        // And focus the window that was waiting, because nothing else will.
        // Focus is the shell's to give — `view.focus` over IPC — so a shell
        // that never placed the window never focuses it either, and what the
        // fallback produced without this was a window on screen that no key
        // reached: visible, laid out, and unusable. Unless it was put away:
        // activation restores, and a minimized or hidden window must not be
        // brought back by the rescue any more than by the idle floor.
        if self.focused == crate::views::NO_VIEW || self.views.get(self.focused).is_none() {
            let wants_focus = ids.iter().copied().find(|id| {
                self.views
                    .get(*id)
                    .is_some_and(|view| view.visible && !view.minimized)
            });
            if let Some(id) = wants_focus {
                crate::apply::focus_view(self, id);
            }
        }
    }

    /// The bounding rectangle of every output, which is what the shell spans.
    ///
    /// The origin is the top-left of the leftmost/topmost output, not `(0, 0)`:
    /// a monitor arranged to the left of the first one lives at a negative
    /// coordinate, and a shell whose rectangle started at zero would not cover
    /// it. The far edge is added wide, because `output.configure` accepts any
    /// `x`/`y` and `loc + size` overflows `i32` on values it is free to send.
    ///
    /// Not gated on the web engine: the layout watchdog needs it too, and a
    /// compositor built without a shell still has outputs to lay windows out
    /// across.
    pub fn layout_size(&self) -> Rectangle<i32, Logical> {
        let (mut min, mut max) = ((i32::MAX, i32::MAX), (i32::MIN, i32::MIN));
        let mut any = false;
        for output in self.space.outputs() {
            let Some(geometry) = self.space.output_geometry(output) else {
                continue;
            };
            any = true;
            min.0 = min.0.min(geometry.loc.x);
            min.1 = min.1.min(geometry.loc.y);
            max.0 = max.0.max(
                (geometry.loc.x as i64 + geometry.size.w as i64)
                    .min(i32::MAX as i64)
                    .max(i32::MIN as i64) as i32,
            );
            max.1 = max.1.max(
                (geometry.loc.y as i64 + geometry.size.h as i64)
                    .min(i32::MAX as i64)
                    .max(i32::MIN as i64) as i32,
            );
        }
        if !any || min.0 > max.0 || min.1 > max.1 {
            return Rectangle::default();
        }
        let size = (
            (max.0 as i64 - min.0 as i64).min(i32::MAX as i64) as i32,
            (max.1 as i64 - min.1 as i64).min(i32::MAX as i64) as i32,
        );
        Rectangle::new(min.into(), size.into())
    }

    /// How fast the shell is painting, as a rate rather than a total.
    ///
    /// The total says whether the shell ever painted, which is what it was
    /// added for. It does not say whether the desktop is keeping up: a shell
    /// producing four frames a second and one producing sixty look identical
    /// in a counter that only goes up, and they are not the same desktop.
    ///
    /// Counted here rather than in the render path because this is the shell's
    /// own rate — the frames it produced — and not the compositor's. A frame
    /// the shell painted that was superseded before anything drew it still
    /// cost the engine what it cost.
    ///
    /// A rate says how much and not how *evenly*, which is why the line below
    /// carries the gaps as well: a steady 26 frames a second and a 26 that
    /// stalls for 200 ms once a second are the same rate and not the same
    /// desktop. `crate::shell_pacing` defines the gaps, the two thresholds and
    /// the attribution to a window; this is the window, the panel's period and
    /// the line.
    pub fn report_shell_rate(&mut self) {
        // Nothing below can say anything: `shell_rate_verbose` is off and the
        // debug line is filtered out. Return before reading the clock and
        // moving the mark, which is the whole cost of a tick on a desktop
        // nobody asked to measure.
        if !self.shell_rate_verbose && !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let now = std::time::Instant::now();
        let Some((previous, at)) = self.shell_rate_mark else {
            // The first tick has nothing to compare against.
            self.shell_rate_mark = Some((self.shell_frames, now));
            return;
        };
        let elapsed = now.duration_since(at).as_secs_f64();
        if elapsed < 0.5 {
            return;
        }
        let painted = self.shell_frames.saturating_sub(previous);
        self.shell_rate_mark = Some((self.shell_frames, now));

        if !self.shell_rate_verbose {
            // Still worth a line for anyone already reading at debug, and
            // still not worth one for a desktop nobody is touching.
            if painted > 0 {
                tracing::debug!("shell: {:.1} frames/s", painted as f64 / elapsed);
            }
            return;
        }
        // Zero included when this is on: "the shell painted nothing for four
        // seconds" is the interesting half of a paint rate, and a series with
        // the gaps left out cannot show it.
        //
        // One line, and the shape of it is a contract: `scripts/bench-shell.py`
        // reads the half after `shell-pacing:` as plain `key=value` pairs, and
        // `docs/debugging.md` quotes the human half. Anything added here has to
        // be a key rather than a reworded sentence, and a key that is absent —
        // the gap statistics of a window the shell barely painted in — has to
        // read as absent rather than as a zero.
        let period = self.shell_frame_period();
        let window_ms = (elapsed * 1e3).round() as u64;
        let period_ms = period.as_secs_f64() * 1e3;
        let stats = self.shell_pacing.window(at, now, period);
        let rate = painted as f64 / elapsed;
        match stats.gaps {
            Some(gaps) => tracing::info!(
                "shell: {rate:.1} frames/s ({painted} in {elapsed:.2}s) shell-pacing: \
                 window_ms={window_ms} count={} period_ms={period_ms:.2} \
                 gap_p50_ms={:.2} gap_p95_ms={:.2} gap_max_ms={:.2} \
                 hitches={} stalls={}",
                stats.count,
                gaps.p50_ms,
                gaps.p95_ms,
                gaps.max_ms,
                gaps.hitches,
                gaps.stalls
            ),
            None => tracing::info!(
                "shell: {rate:.1} frames/s ({painted} in {elapsed:.2}s) shell-pacing: \
                 window_ms={window_ms} count={} period_ms={period_ms:.2}",
                stats.count
            ),
        }
    }

    /// Stamp the arrival of a shell frame for the gap metric.
    ///
    /// Called from the two places a frame is counted, so that a WebKit handover
    /// and an out-of-process commit feed one series — the same reason
    /// `shell_frames` is counted at both.
    ///
    /// Gated on `VIEWPORT_SHELL_RATE` and not on debug logging, because the
    /// ring has exactly one reader: the `shell-pacing:` half of the line
    /// `report_shell_rate` prints, which is the half that returns before the
    /// window is computed when the variable is off. At DEBUG alone that early
    /// return means the instants are written and never read, so a clock read
    /// per shell frame would be paid for numbers nothing prints. The `frames/s`
    /// line a DEBUG-only session gets is the counter, not this ring.
    pub fn note_shell_frame(&mut self) {
        if !self.shell_rate_verbose {
            return;
        }
        self.shell_pacing.record(std::time::Instant::now());
    }

    /// The refresh interval the gap metric is measured against.
    ///
    /// The fastest output's, because the shell is one buffer shown on all of
    /// them and the screen that can show a frame soonest is the one whose
    /// cadence it is being invited at — the same choice, and for the same
    /// reason, as `frame_interval`. This is a second function rather than a
    /// call to that one because the fallback is part of the metric: 1/60 s is
    /// the number `docs/benchmarks.md` prints, and it is what a nested or
    /// headless run reports while no output has said what it can do.
    fn shell_frame_period(&self) -> std::time::Duration {
        self.space
            .outputs()
            .filter_map(|output| output.current_mode())
            .map(|mode| {
                std::time::Duration::from_nanos(1_000_000_000_000 / mode.refresh.max(1) as u64)
            })
            .min()
            .unwrap_or(std::time::Duration::from_micros(16_667))
    }

    /// Work out what is under the pointer again, without it having moved.
    ///
    /// A pointer's focus is decided when it moves. Anything else that changes
    /// what is under it — the shell drawing a notification over a window, a
    /// window opening beneath it, the overview coming up — leaves that focus
    /// describing a desktop that no longer exists, and the next click goes
    /// wherever the last motion said.
    ///
    /// Sent as a motion to the position it is already at, which is how a
    /// Wayland compositor says "the same pointer, somewhere else in the
    /// stack": clients receive leave and enter as they should, and one that
    /// tracks the pointer sees no jump because there is none.
    ///
    /// Hands back what the motion found. This is the same hit test a caller
    /// like the axis path would otherwise run again at the same position, and
    /// `surface_under` walks the whole window stack — so the answer travels
    /// with the call that has to compute it anyway.
    pub fn refresh_pointer_focus(&mut self) -> Option<(WlSurface, Point<f64, Logical>)> {
        // A focus question is being asked now, so whatever a drag left queued
        // is answered by this call and needs no second re-hit-test later. The
        // early returns below are answers too — a locked pointer is
        // deliberately not re-aimed.
        self.pointer_refresh_pending = false;
        let pointer = self.seat.get_pointer()?;
        let location = pointer.current_location();
        let under = self.surface_under(location);

        // A capture whose window the keyboard has left is over before the
        // question below is asked. Ending it here rather than only where the
        // keyboard moves is what makes the release stick: every stack change
        // already comes through this function, so a capture cannot outlive
        // the focus in a frame the compositor never re-examined it in.
        self.end_capture_if_keyboard_left();

        // A captured pointer is never re-aimed, whatever the stack did.
        //
        // The motion below is the composer's way of saying "the same pointer,
        // somewhere else in the stack": it is dispatched to the surface now
        // under `location`, and that surface is a client. For a client that
        // asked for a lock, that motion is an absolute position in its own
        // coordinates — and a game reads every absolute position as aim. So
        // every unrelated change to the shell's stack became camera motion:
        // pressing Mod4 makes the bar appear, and the bar appearing is an
        // overlay rectangle changing, which lands here (`set_shell_overlays`),
        // and the game under the cursor got a motion event out of a keystroke
        // that never touched the mouse. Measured on an X11 client with
        // `_GTK_FRAME_EXTENTS`: the window's own warp says (400, 300) and the
        // synthetic motion said (408, 308) — the frame extents, because the
        // hint is surface-local and the game's coordinates are not — which
        // the game credits as a shot that landed right and then down.
        //
        // The focus the lock holds does not need this: a lock is a capture of
        // a pointer that is not moving, so "what is under the pointer" is the
        // client's question to ask, not the shell's, and a leave/enter caused
        // by the shell would end the capture (`ConstraintRemove::PointerLeave`)
        // — the very churn that hands a game a recenter error. Skipped, and
        // the hit test is still answered for the callers that need it.
        //
        // The lock is asked about on the surface holding the pointer's focus
        // first, because that is where it lives — not on `under`, which is
        // whatever the stack now puts under the cursor. A menu opened over a
        // captured pointer is `under`, and it has no constraint: checking it
        // alone let the motion through, the focus left the locked surface,
        // and the enter back on close carried the cursor's position as an
        // absolute motion — which Xwayland hands the game as aim, a shot
        // fired by closing a menu. `under` is still asked, for the moment
        // between a lock activating and the focus catching up to it.
        if self.pointer_locked(&pointer, pointer.current_focus().as_ref())
            || self.pointer_locked(&pointer, under.as_ref().map(|(surface, _)| surface))
        {
            return under;
        }

        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let time = smithay::backend::input::InputTime::now();
        pointer.motion(
            self,
            under.clone(),
            &smithay::input::pointer::MotionEvent {
                location,
                serial,
                time,
            },
        );
        pointer.frame(self);
        under
    }

    /// Whether this surface holds the pointer locked.
    ///
    /// The same question [`Self::pointer_constraint`] answers for the motion
    /// paths, reduced to the one bit a caller that only has to decide "may I
    /// send this client a position" needs. Kept next to `refresh_pointer_focus`
    /// rather than reached for through `input`, which owns the confinement
    /// arithmetic this has no use for.
    fn pointer_locked(
        &self,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        surface: Option<&WlSurface>,
    ) -> bool {
        use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraint};

        let Some(surface) = surface else {
            return false;
        };
        with_pointer_constraint(surface, pointer, |constraint| {
            matches!(constraint.as_deref(), Some(PointerConstraint::Locked(_)))
                && constraint.is_some_and(|constraint| constraint.is_active())
        })
    }

    /// End the pointer's capture if its window is one the desk has moved on
    /// from.
    ///
    /// A lock is the compositor promising not to re-aim the pointer, and
    /// [`Self::refresh_pointer_focus`] keeps that promise by not sending the
    /// motion that would leave the surface — which is also the motion Smithay
    /// ends a constraint on. So nothing else ends one: a window the shell
    /// takes off the screen, or one whose keyboard goes to the overview or a
    /// launcher, keeps a capture nobody is using, the cursor stays hidden,
    /// and the next click lands in a window that is not there.
    ///
    /// `done` is asked about the view holding the capture; a lock that is not
    /// active is not one to end, and a surface with no view behind it — the
    /// shell's page, a layer surface — never holds one of these.
    ///
    /// Returns whether `unlocked` was sent. A caller outside
    /// `refresh_pointer_focus` still has to recompute the pointer's focus
    /// afterwards: ending the lock does not send the leave, it only makes it
    /// allowed again.
    fn end_pointer_capture(&mut self, done: impl FnOnce(u32) -> bool) -> bool {
        use smithay::wayland::pointer_constraints::with_pointer_constraint;

        let Some(pointer) = self.seat.get_pointer() else {
            return false;
        };
        let Some(surface) = pointer.current_focus() else {
            return false;
        };
        let owning_root = crate::handlers::compositor::owning_root_surface(&surface);
        let Some(held) = self.views.find_by_surface(&owning_root).map(|view| view.id) else {
            return false;
        };
        if !done(held) {
            return false;
        }
        let ended = with_pointer_constraint(&surface, &pointer, |constraint| {
            let Some(constraint) = constraint else {
                return false;
            };
            if !constraint.is_active() {
                return false;
            }
            constraint.deactivate();
            true
        });
        if ended {
            tracing::info!("pointer: a capture ended; view {held} is no longer the one in use");
        }
        ended
    }

    fn clear_remembered_confinement_if(&mut self, mut pred: impl FnMut(Option<u32>) -> bool) {
        use smithay::reexports::wayland_server::Resource as _;

        let clear = self.remembered_confinement.as_ref().is_some_and(|rem| {
            let root = crate::handlers::compositor::owning_root_surface(&rem.surface);
            let id = self.views.find_by_surface(&root).map(|v| v.id);
            !rem.surface.is_alive() || pred(id)
        });
        if clear {
            self.remembered_confinement = None;
        }
    }

    /// Where the keyboard is, as a capture policy needs it.
    ///
    /// A capture belongs to the window the person is on, and the keyboard is
    /// how this compositor says which one that is. `Nothing` is not a verdict
    /// — a lock is routinely asked for in the same frame the focus is set —
    /// so only `Elsewhere`, or a different window, ends one. `Elsewhere` is
    /// a surface that is not a window at all: the shell's page, a launcher,
    /// the lock screen.
    fn keyboard_holder(&self) -> KeyboardHolder {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return KeyboardHolder::Nothing;
        };
        let Some(focus) = keyboard.current_focus() else {
            return KeyboardHolder::Nothing;
        };
        match self.views.find_by_surface(focus.surface()) {
            Some(view) => KeyboardHolder::View(view.id),
            None => KeyboardHolder::Elsewhere,
        }
    }

    /// End a capture the keyboard has already left.
    ///
    /// The other half of the same policy: a window keeps its lock while it is
    /// the one with the keyboard or still what the pointer is over, so a menu
    /// opening over a captured game does not end the capture (`FIXES` #64).
    /// Once the keyboard is on another window — or on the shell page, which
    /// is what the overview and a launcher give it — the capture is a pointer
    /// this desk no longer has a use for.
    fn end_capture_if_keyboard_left(&mut self) {
        let keep = match self.keyboard_holder() {
            KeyboardHolder::Nothing => {
                self.clear_remembered_confinement_if(|id| id.is_none());
                return;
            }
            KeyboardHolder::View(focused) => Some(focused),
            KeyboardHolder::Elsewhere => None,
        };
        self.clear_remembered_confinement_if(|id| id.is_none() || id != keep);
        self.end_pointer_capture(|held| Some(held) != keep);
    }

    /// End a capture held by a window that is being put away.
    ///
    /// `view.visible false` and `view.minimized true` reach the compositor
    /// from the shell, which is how a workspace switch, a minimize and a
    /// close all arrive. The keyboard need not have moved yet — a page hides
    /// the windows before it says where the focus goes — so this asks about
    /// the window, not about the focus, and recomputes the pointer's focus
    /// itself: the hide is the event, and nothing else would recompute it
    /// until the person moved a mouse they cannot see.
    pub(crate) fn release_capture_of(&mut self, id: u32) {
        self.clear_remembered_confinement_if(|rem| rem.is_none() || rem == Some(id));
        if self.end_pointer_capture(|held| held == id) {
            let _ = self.refresh_pointer_focus();
        }
    }

    /// End whatever capture the pointer holds, and re-aim it.
    ///
    /// For the desk being handed to the shell page — the overview, a
    /// launcher — where no window is the one being used, whichever view the
    /// capture names.
    pub(crate) fn release_any_capture(&mut self) {
        self.remembered_confinement = None;
        if self.end_pointer_capture(|_held| true) {
            let _ = self.refresh_pointer_focus();
        }
    }

    /// Remember a serial the compositor issued for an input event a person
    /// performed, so an `xdg-activation` token naming it can be trusted.
    ///
    /// The list is capped and entries older than the token freshness window
    /// are dropped on the way in: an old serial is not evidence of the
    /// action that caused a request minutes later.
    pub(crate) fn note_user_action_serial(&mut self, serial: smithay::utils::Serial) {
        const FRESH_FOR: std::time::Duration = std::time::Duration::from_secs(10);
        const KEEP: usize = 16;
        let now = std::time::Instant::now();
        self.user_action_serials
            .retain(|(_, at)| now.saturating_duration_since(*at) <= FRESH_FOR);
        self.user_action_serials.push((serial, now));
        if self.user_action_serials.len() > KEEP {
            let drop = self.user_action_serials.len() - KEEP;
            self.user_action_serials.drain(..drop);
        }
    }

    /// Whether `serial` names an input event a person performed recently.
    pub(crate) fn user_action_serial_valid(&self, serial: smithay::utils::Serial) -> bool {
        const FRESH_FOR: std::time::Duration = std::time::Duration::from_secs(10);
        let now = std::time::Instant::now();
        self.user_action_serials.iter().any(|(issued, at)| {
            *issued == serial && now.saturating_duration_since(*at) <= FRESH_FOR
        })
    }

    /// Whether a capture on `view` may be taken right now.
    ///
    /// The activation half of [`Self::end_capture_if_keyboard_left`]: a lock
    /// that was ended because the keyboard moved must not be re-taken by the
    /// next motion over the same window, or the release would last one mouse
    /// move. `Nothing` stays allowed for the same reason it is not a verdict
    /// there.
    pub(crate) fn may_capture(&self, view: u32) -> bool {
        match self.keyboard_holder() {
            KeyboardHolder::Nothing => true,
            KeyboardHolder::View(focused) => focused == view,
            KeyboardHolder::Elsewhere => false,
        }
    }

    /// Longest a shell may go without a sample when nothing it draws changed.
    ///
    /// A page that starts or restarts has no state of its own, and on a quiet
    /// desktop no change-driven tick would ever give it any; the heartbeat
    /// bounds how long the bar can stay blank.
    const STATUS_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(30);

    /// Sample the machine and tell the shell, because something asked for it.
    ///
    /// `Request::StatusRefresh` reaches here, so this always sends: an
    /// explicit refresh is a page asking for state, and answering that
    /// nothing changed with silence would leave a page that just reloaded
    /// without any.
    pub fn status_tick(&mut self) {
        let sample = self.status.sample();
        self.status.record_published(&sample);
        self.publish_status(sample, None);
    }

    /// The same, for a change the compositor already knows the shell must
    /// hear: an OSD, or audio that moved. Always sends.
    pub fn status_tick_with_osd(&mut self, osd: Option<viewport_ipc::event::StatusOsd>) {
        let sample = self.status.sample();
        self.status.record_published(&sample);
        self.publish_status(sample, osd);
    }

    /// The periodic tick, which sends only what the bar would draw
    /// differently.
    ///
    /// The page cannot sample `/proc` itself: it is loaded from file:// or
    /// http://, and neither origin can read it. The numbers are rates, so they
    /// still have to be read every two seconds; what no longer has to happen
    /// is a message and a JS evaluation for every reading. Comparing the
    /// displayed shape here keeps the wake-up for when there is something to
    /// say, while the heartbeat keeps a shell that connected in between from
    /// waiting for one.
    pub fn status_tick_periodic(&mut self) {
        // A bar with no status module and no widget that reads one has nothing
        // this sampler could change, so it does not read /proc or queue the
        // worker's `statvfs`/`wpctl` job at all.
        if !self.status.wanted() {
            return;
        }
        // Nobody is attached to draw it. The `/proc` half is still read — it
        // is a few files, and it is what keeps the next CPU and network figure
        // a rate rather than an average over the whole time the shell was
        // away — but the half that forks `wpctl` per audio node and `statvfs`es
        // every configured mount is not asked for, because its answer would go
        // to `Ipc::broadcast`'s empty map and to no page.
        let pages = self.shell_pages();
        let sample = self
            .status
            .sample_with_slow(status_is_heard(self.ipc.client_count(), pages));
        let now = std::time::Instant::now();
        if self
            .status
            .should_publish_periodic(&sample, Self::STATUS_HEARTBEAT, now)
        {
            self.publish_status(sample, None);
        }
    }

    /// How many shell pages in this process are drawing the desktop.
    ///
    /// Zero in every build without `wpe`: that backend's shell is a page here
    /// and never touches the control socket, while the out-of-process ones are
    /// socket clients and are counted by [`status_is_heard`]'s other argument.
    fn shell_pages(&self) -> usize {
        #[cfg(feature = "wpe")]
        {
            self.shells.len()
        }
        #[cfg(not(feature = "wpe"))]
        {
            0
        }
    }

    /// Put one sample on the wire, in the shape the shell reads.
    fn publish_status(
        &mut self,
        sample: crate::status::Sample,
        osd: Option<viewport_ipc::event::StatusOsd>,
    ) {
        let event = viewport_ipc::Event::StatusUpdate {
            // -1 rather than absent, which is what the bar tests for.
            cpu: sample.cpu.unwrap_or(-1.0),
            memory: sample.memory.unwrap_or(-1.0),
            load: sample.load[0],
            net_rx: sample.net_rx,
            net_tx: sample.net_tx,
            disk_free: sample.disk_free,
            disk_total: sample.disk_total,
            mounts: sample
                .mounts
                .into_iter()
                .map(|m| viewport_ipc::event::MountUsage {
                    path: m.path,
                    free: m.free,
                    total: m.total,
                })
                .collect(),
            // -1 rather than absent, matching cpu/memory: the widget tests for
            // it the same way.
            volume: sample.volume.unwrap_or(-1.0),
            muted: sample.muted.unwrap_or(false),
            // -1 rather than absent, matching volume: the mic widget tests
            // for it the same way.
            mic_volume: sample.mic_volume.unwrap_or(-1.0),
            mic_muted: sample.mic_muted.unwrap_or(false),
            brightness: sample.brightness.unwrap_or(-1.0),
            osd,
        };
        self.notify(&event);
    }

    /// Tell the idle machinery whether anything is holding it off.
    ///
    /// Dead surfaces are dropped first: a client that exits without releasing
    /// its inhibitor would otherwise pin its last buffer and its pool for the
    /// rest of the session, and it is in no position to say so.
    ///
    /// `docs/protocols.md` § Idle promises inhibitors count only while their
    /// surface is mapped — a paused video on a hidden workspace is not keeping
    /// anyone awake. The protocol says the same ("if the surface is destroyed,
    /// unmapped, becomes occluded, loses visibility ... the idle inhibitor
    /// will not be honored"). A dead surface is still pruned from the list so
    /// its last buffer is not pinned, but whether it currently counts is a
    /// separate question asked below.
    pub fn refresh_idle_inhibit(&mut self) {
        use smithay::utils::IsAlive as _;
        self.idle_inhibitors.retain(|(surface, _)| surface.alive());
        let wayland_inhibited = self
            .idle_inhibitors
            .iter()
            .any(|(surface, _)| self.idle_inhibitor_surface_counts(surface));
        // Any of the three is enough. A film inhibits over the bus and a
        // full-screen game over Wayland, and a session that honoured only the
        // protocol would blank under the first of those — which is most of
        // them. A window rule is the third: the user saying a window should
        // keep the session awake whether or not the client asked.
        let inhibited = wayland_inhibited
            || self.bus_inhibitors.inhibited()
            || self.views.iter().any(|view| view.rule_idle_inhibit);
        self.idle.set_inhibited(inhibited);
        self.idle_notifier_state.set_is_inhibited(inhibited);
    }

    /// Whether an inhibitor attached to `surface` is currently allowed to
    /// count: the surface has to be alive and on screen.
    ///
    /// A managed view counts only while mapped and visible (not hidden on
    /// another workspace and not minimized). A surface with no view — a layer
    /// surface, say — counts while it still presents a buffer, because there
    /// is no shell visibility to consult for it. A bare `wl_surface` created
    /// but never mapped has no buffer and therefore does not hold idle off.
    fn idle_inhibitor_surface_counts(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> bool {
        use smithay::utils::IsAlive as _;
        if !surface.alive() {
            return false;
        }
        if let Some(view) = self.views.find_by_surface(surface) {
            return view.mapped && view.visible && !view.minimized;
        }
        smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
            state.buffer().is_some()
        })
        .unwrap_or(false)
    }

    /// Whether `refresh_idle_inhibit` could answer differently than it did
    /// last tick.
    ///
    /// With no idle policy the refresh still has a job: the idle-notifier
    /// protocol reports whether something is holding idle off, and a client
    /// that takes or releases an inhibitor changes that answer whether or not
    /// this session blanks on a deadline. `idle.inhibited` is the previous
    /// answer, so it keeps the refresh running until a hold that went away has
    /// been cleared too.
    fn idle_inhibit_refresh_needed(&self) -> bool {
        self.idle_settings.wanted()
            || self.idle.inhibited()
            || !self.idle_inhibitors.is_empty()
            || self.bus_inhibitors.inhibited()
            || self.views.iter().any(|view| view.rule_idle_inhibit)
    }

    /// One idle tick: lock and blank when their deadlines pass.
    pub fn idle_tick(&mut self) {
        // A dead Wayland inhibitor is the one thing nothing else notices, so
        // this is still every tick while one exists — but not while there is
        // no policy and nothing to hold it off.
        if self.idle_inhibit_refresh_needed() {
            self.refresh_idle_inhibit();
        }
        if !self.idle_settings.wanted() {
            return;
        }
        let elapsed = self.idle.elapsed();
        // The idle dim: ramp the brightness down across the idle window so the
        // panel spends it at falling drive rather than full-then-off. Applied
        // every tick while the policy is on; any input resets it to 1.0.
        let level = self.idle_settings.dim_level(elapsed);
        self.set_idle_dim(level);
        let actions = self.idle.tick(&self.idle_settings, elapsed);
        if actions.lock {
            tracing::info!("idle for {}s; locking", elapsed.as_secs());
            // An idle lock leaves the screen blanked when the delay runs out —
            // the desk went dark on its own and should not flash bright with the
            // locker; the lock screen appears when input wakes it.
            self.lock_next_stays_blanked = true;
            self.lock_session();
        }
        if actions.blank {
            tracing::info!("idle for {}s; blanking", elapsed.as_secs());
            // Already flagged by `tick`, so only the screens are left to turn
            // off — `blank_screens` would be a no-op on the flag and is not
            // used here to keep the deadline's bookkeeping in one place.
            self.set_outputs_enabled(false);
        }
    }

    /// Set the idle dim brightness multiplier and reach it to the panels. A
    /// no-op when the level has not moved, so a tick that changes nothing
    /// programmes no gamma.
    pub fn set_idle_dim(&mut self, level: f64) {
        if (self.idle_dim - level).abs() < 1e-9 {
            return;
        }
        self.idle_dim = level;
        self.refresh_gamma_all();
    }
}

impl ViewportState {
    /// The pointer was used, so the hide deadline starts again.
    ///
    /// Called for pointer, tablet and touch input and for nothing else.
    /// Typing deliberately does not count: someone writing with the mouse
    /// parked over the text is exactly who asked for this, and waking the
    /// cursor on every keystroke would leave it up the whole time.
    pub fn cursor_activity(&mut self) {
        if !self.cursor_hide.wanted() {
            return;
        }
        if self.cursor_hide.activity() {
            // It was off the screen. Nothing else would draw it: this
            // compositor draws on damage, and there is none.
            self.needs_render = true;
        }
        self.arm_cursor_hide();
    }

    /// Start the countdown, if it is not already running.
    ///
    /// Armed once and re-armed by its own expiry rather than on every motion
    /// event — see [`crate::cursor::Tick::Wait`].
    pub fn arm_cursor_hide(&mut self) {
        if self.cursor_hide_armed {
            return;
        }
        let Some(after) = self.cursor_hide.after() else {
            return;
        };
        self.arm_cursor_hide_in(after);
    }

    /// Arm it for a particular stretch: the whole deadline, or what a tick
    /// that came around early found was left of it.
    fn arm_cursor_hide_in(&mut self, after: std::time::Duration) {
        self.cursor_hide_armed = self.cursor_hide_timer.arm(&self.loop_handle, after);
    }

    /// One turn of the hide deadline: take the pointer away, or wait out what
    /// is left of it.
    fn cursor_hide_tick(&mut self) {
        self.cursor_hide_armed = false;
        let elapsed = self.cursor_hide.idle_for();
        match self.cursor_hide.tick(elapsed) {
            crate::cursor::Tick::Hide => {
                tracing::debug!("the pointer has been still for {elapsed:?}; hiding it");
                // The image is gone as far as `cursor_for` is concerned, but
                // what is on the screen is the last frame, which has it. One
                // more frame is what actually removes it.
                self.needs_render = true;
            }
            crate::cursor::Tick::Wait(left) => {
                self.arm_cursor_hide_in(left);
            }
            crate::cursor::Tick::Nothing => {}
        }
    }

    /// Ask for the frame that replaces an animated cursor's current one.
    ///
    /// The theme says how long the frame on screen lasts, and nothing else will
    /// ask for the next one: a themed cursor is drawn by this compositor, so it
    /// has no client committing and makes no damage, and on a still desktop the
    /// desktop simply stopped rendering. A spinner therefore sat frozen until
    /// some unrelated input forced a frame, and then jumped several frames at
    /// once.
    ///
    /// Called by a backend after the frame it built is on its way to a display,
    /// with [`crate::render::Frame::cursor_deadline`]. Never from the frame
    /// builder itself: a screencopy builds the same frame and shows nothing, so
    /// arming there had a screenshot drive the desktop's animation.
    ///
    /// The wait handed in is already this screen's: `cursor_for` clamps the
    /// theme's delay with `frame_interval_of` for the output it resolved the
    /// image for, because that is the one place that knows which head is being
    /// drawn. Nothing is clamped here on purpose — the desk-wide
    /// `frame_interval` is the *fastest* output's period, and taking it at arm
    /// time built a 60 Hz screen's spinner at a 240 Hz panel's pace, throwing
    /// away three frames in four before anyone saw them.
    pub(crate) fn arm_cursor_frame(&mut self, next: Option<std::time::Duration>) {
        let Some(next) = next else {
            // A still cursor: one frame, or a theme that shipped no timing
            // data. Nothing is due and nothing should be scheduled.
            return;
        };
        if !self.cursor_frame_timer.arm(&self.loop_handle, next) {
            tracing::warn!(
                "animated cursor: the next frame in {next:?} could not be scheduled; \
                 the spinner will stay on this frame until something else draws"
            );
        }
    }

    /// One turn of the cursor animation: draw the frame that has come due.
    ///
    /// The image itself is selected in the render path from the time the frame
    /// is built, so there is no frame counter to keep here — this only has to
    /// make sure a frame gets built, and the backend that presents it arms the
    /// next deadline from the frame it handed to the display. A pointer that
    /// went away in the meantime draws nothing and schedules nothing, which is
    /// what stops the animation.
    fn cursor_frame_tick(&mut self) {
        if self.cursor_hide.hidden() {
            return;
        }
        // Only the screen under the pointer shows a different picture:
        // `cursor_for` resolves the image for the one output whose geometry
        // contains the pointer and returns `Hidden` for every other, so this
        // frame cannot change what any other head shows. `needs_render` here
        // asked for a frame on *every* output instead, which recomposited the
        // whole desk — a second monitor attempting and discarding a frame per
        // animation step, at the spinner's rate, for a cursor that is only on
        // the first. The same over-render `mark_pointer_outputs_dirty` avoids
        // for motion, and `mark_output_dirty` is the same answer: it names one
        // output, dirties the mirror sinks fed from it, and falls back to every
        // output by itself when there is no CRTC to name — the nested and
        // headless backends, which redraw continuously anyway.
        let output = self
            .seat
            .get_pointer()
            .map(|pointer| pointer.current_location())
            .and_then(|at| self.space.output_under(at).next().cloned());
        match output {
            Some(output) => self.mark_output_dirty(&output),
            // A pointer on no screen at all is not a cursor picture this can
            // promise to repair, which is the safe answer.
            None => self.needs_render = true,
        }
        self.render_if_needed();
        let _ = self.display_handle.flush_clients();
    }

    /// Snapshot the monitors and start the clock on putting them back.
    ///
    /// A monitor change is the one setting that can take away the thing you
    /// would need in order to undo it. A mode the panel will drive but the
    /// display will not, a scale that puts the dialog off the edge, a rotation
    /// on the wrong screen, the wrong monitor switched off — every one of
    /// those ends with a person looking at a black rectangle and no way back
    /// except a TTY. Every desktop that lets a screen be reconfigured answers
    /// this the same way, and so does `docs/ipc.md`, which has described the
    /// countdown since before there was one: the change applies, and it comes
    /// back off in twelve seconds unless somebody says they can see it.
    ///
    /// That promise was documented and not implemented — `output.confirm` was
    /// a handler with an empty body and a comment saying nothing arms a
    /// revert. Anything that read the documentation and skipped the
    /// confirmation therefore kept a mode that had blanked the screen, which
    /// is the exact failure the sentence was written to rule out.
    ///
    /// The snapshot is taken *before* the change, and only when there is not
    /// one already: two configurations inside the window are one change as far
    /// as undoing goes, and the state worth going back to is the one from
    /// before the first of them. A panel setting a mode and a scale as two
    /// messages is the ordinary case of that, not a corner.
    pub fn arm_output_revert(&mut self) {
        if self.output_revert.is_none() {
            // One head's worth of "put it back" is `Head::as_change`, which
            // carries the head's VRR *policy* rather than the protocol's
            // boolean: `fullscreen` restored from a bit comes back as `always`.
            let before: Vec<crate::output_management::HeadChange> = self
                .heads()
                .into_iter()
                .map(|head| head.as_change())
                .collect();
            self.output_revert_prior_touched = Some(self.output_settings_touched.clone());
            // The heads above never name a mirror sink (`heads()` filters
            // them out: a sink is not a head), so the topology has to be
            // snapshotted alongside them or an unconfirmed mirror change
            // cannot be undone — `apply_output_configuration` never touches
            // `output_mirrors`, and the tick below restores what is recorded
            // here.
            self.output_revert_mirrors = Some(self.output_mirrors.clone());
            self.output_revert = Some(before);
        }

        self.output_revert_timer
            .arm(&self.loop_handle, output_revert_after());
    }

    /// Nobody said they could see it. Put the monitors back.
    pub(crate) fn output_revert_tick(&mut self) {
        if self.locked {
            if self.output_revert.is_some() {
                self.output_revert_timer
                    .arm(&self.loop_handle, std::time::Duration::from_secs(1));
            }
            return;
        }
        let Some(before) = self.output_revert.take() else {
            return;
        };
        if let Some(prior) = self.output_revert_prior_touched.take() {
            self.output_settings_touched = prior;
        }
        tracing::warn!(
            "no output.confirm within {:?}; putting the monitors back where they were",
            output_revert_after()
        );
        // Through the same path wlr-output-management applies a configuration
        // rather than a restore written twice: it revalidates, it refuses to
        // leave the desk with every screen off, and it runs the tail — the
        // windows remapped, the clients told, the frame asked for — that a
        // half-written undo would forget.
        if !self.apply_output_configuration(&before, false) {
            tracing::error!("could not put the monitors back; leaving them as they are");
        }
        // The heads just restored never name a mirror sink, so the topology
        // snapshotted by `arm_output_revert` is put back here: sinks that
        // were mirroring when the change went unconfirmed go back behind
        // their source, and sinks created by the unconfirmed change are
        // detached (which maps them back as ordinary heads). `configure_mirror`
        // refuses a sink whose mode/scale no longer matches its source, and
        // one that is gone — a removal leaves no sink to restore, and a mode
        // refused by the CRTC above can leave a pair unmirrorable — so each
        // entry is best-effort and logged rather than fatal: the desk is
        // already back where it was for every non-mirror head.
        if let Some(want) = self.output_revert_mirrors.take() {
            let sinks: Vec<String> = self
                .physical_outputs()
                .into_iter()
                .map(|output| output.name())
                .filter(|name| {
                    self.output_mirrors.get(name) != want.get(name)
                        || !self.output_mirrors.contains_key(name) != !want.contains_key(name)
                })
                .collect();
            for name in sinks {
                let Some(sink) = self.any_output_by_name(&name) else {
                    continue;
                };
                let source = want.get(&name).map(String::as_str);
                if let Err(e) = self.configure_mirror(&sink, source) {
                    tracing::warn!("revert: could not restore mirror topology for {name}: {e}");
                }
            }
        }
        self.advertise_outputs();
        self.notify_output_layout();
        self.needs_render = true;
    }

    /// Somebody can see it: drop the snapshot and let the deadline lapse.
    ///
    /// The timer is not disarmed, only orphaned. Its tick finds no snapshot
    /// and does nothing, which is one branch rather than two syscalls and two
    /// ways for the two to disagree.
    pub fn confirm_output_revert(&mut self) {
        self.output_revert_prior_touched = None;
        let mirrors = self.output_revert_mirrors.take();
        if let Some(confirmed) = self.output_revert.take() {
            let mut names: std::collections::BTreeSet<String> =
                confirmed.into_iter().map(|change| change.name).collect();
            if let Some(mirrors) = mirrors {
                // A mirror sink is omitted from `heads()` and so from the
                // confirmed head snapshot; a sink detached during the window
                // is named only by the mirror topology. Confirm its new
                // independent overlay here too, matching an attach whose sink
                // was already a head in the snapshot.
                names.extend(mirrors.into_keys());
            }
            for name in names {
                if self.output_settings_touched.contains(&name) {
                    if let Some(output) = self.any_output_by_name(&name) {
                        let overlay = self.output_overlay_for(&output);
                        self.saved_output_overlays.insert(name, overlay);
                    }
                }
            }
            tracing::info!("the output configuration was confirmed");
        }
    }

    /// Write down where an output is and how it is turned.
    ///
    /// Every deliberate arrangement goes through here: the config file, the
    /// shell's `output.configure`, wlr-output-management, and the first sight
    /// of a connector. What is not written down is the placement the backend
    /// invents while bringing a monitor up, which is the thing being corrected.
    pub fn remember_output(&mut self, output: &Output) {
        let Some(geometry) = self.space.output_geometry(output) else {
            // Off, or not mapped yet. Its old entry is the one worth keeping:
            // that is where it goes when it comes back.
            return;
        };
        self.output_memory.insert(
            output.name(),
            RememberedOutput {
                x: geometry.loc.x,
                y: geometry.loc.y,
                transform: output.current_transform(),
                scale: output.current_scale().fractional_scale(),
                mode: output.current_mode(),
            },
        );
    }

    /// Write down how an output is turned, keeping the position it was
    /// arranged at.
    ///
    /// A request that names neither axis is about the mode, the scale, the
    /// rotation or the power. Those arrive on an output whose rectangle is
    /// whatever the backend last put there — and in the middle of a rescan
    /// that is the invented placement, the right edge of whatever happened to
    /// be mapped first. Taking the position from the live geometry there turns
    /// one wake's ordering accident into the arrangement every later wake
    /// restores, which is why a swapped desk stayed swapped.
    ///
    /// Everything else does not drift, so it is refreshed from the live
    /// output; a head with no entry at all still records where it really is,
    /// because there is nothing better to say.
    pub fn remember_output_shape(&mut self, output: &Output) {
        let Some(geometry) = self.space.output_geometry(output) else {
            return;
        };
        let name = output.name();
        let (x, y) = self
            .output_memory
            .get(&name)
            .map(|saved| (saved.x, saved.y))
            .unwrap_or((geometry.loc.x, geometry.loc.y));
        self.output_memory.insert(
            name,
            RememberedOutput {
                x,
                y,
                transform: output.current_transform(),
                scale: output.current_scale().fractional_scale(),
                mode: output.current_mode(),
            },
        );
    }

    /// Put the monitors back the way they were, and note down the ones being
    /// seen for the first time.
    ///
    /// A connector that comes back is a brand new output to the backend: it is
    /// mapped to the right of everything else in connector-enumeration order,
    /// with a default transform and a freshly picked mode. Nothing before this
    /// undid that, so monitors left unplugged for a while came back in the
    /// wrong order and the wrong orientation, and stayed that way until the
    /// session was restarted.
    ///
    /// Through the same path `output.configure` takes, so a restored rotation
    /// resizes the layer map and reaches the shell exactly as a fresh one does.
    /// The restore is replayed rather than made provisional: after DPMS wake,
    /// DisplayPort connectors can return one at a time, and a revert snapshot
    /// taken between them describes that transient one-monitor desk. Reverting
    /// to it twelve seconds later removes the second logical desktop and makes
    /// the two physical heads appear mirrored.
    /// Run before [`Self::apply_output_config`], so a file that names a
    /// position still has the last word.
    pub fn restore_output_layout(&mut self) {
        // Heads whose remembered entry was rejected whole-layout (below) are
        // dropped from the memory at the end of the check, so the desk is
        // not stuck refusing every later restore for a stale entry nobody
        // can repair from inside the compositor.
        let mut rejected: Vec<String> = Vec::new();
        // The whole remembered layout is judged before anything is replayed:
        // replaying head by head through `output.configure` applies each
        // entry on its own terms, so one stale entry (a coordinate or a
        // scale that deserialized unchecked from settings/config) left a
        // half-restored desk while its siblings moved. The rectangles the
        // outputs are already in, and the ones the memory would put them in,
        // are bounded together here — a head whose remembered rectangle is
        // the one it already has needs no replay, and a head with no entry
        // yet is recorded where it landed, as before.
        {
            use crate::output_management::{
                layout_extent, layout_extent_ok, layout_rect_ok, logical_size, output_scale_ok,
            };
            let outputs: Vec<Output> = self.space.outputs().cloned().collect();
            let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
            let mut bad = false;
            for output in &outputs {
                let name = output.name();
                let Some(want) = self.output_memory.get(&name) else {
                    continue;
                };
                // A mode the display does not advertise is filtered out below
                // and the head keeps its current one, so the rectangle that
                // would be validated is the one at the mode it would
                // actually be driven at.
                let mode_size = want
                    .mode
                    .filter(|mode| {
                        output.modes().into_iter().any(|candidate| {
                            candidate.size == mode.size && candidate.refresh == mode.refresh
                        })
                    })
                    .or_else(|| output.current_mode())
                    .map(|mode| mode.size);
                let size =
                    mode_size.and_then(|size| logical_size(size, want.transform, want.scale));
                let (x, y) = (want.x, want.y);
                match size {
                    Some(size)
                        if output_scale_ok(want.scale) && layout_rect_ok(x, y, size.w, size.h) =>
                    {
                        rects.push((x, y, size.w, size.h));
                    }
                    _ => {
                        tracing::warn!(
                            "{name}: remembered {},{} at scale {} is outside the accepted layout; skipping the restore",
                            want.x,
                            want.y,
                            want.scale
                        );
                        bad = true;
                        rejected.push(name.clone());
                    }
                }
            }
            if bad {
                // Nothing replayed; the rejected entries are dropped so the
                // beside-heads are not held hostage forever and the next
                // restore (after the next deliberate arrangement rewrites
                // the memory) proceeds for the heads that are sound.
                for name in &rejected {
                    self.output_memory.remove(name);
                }
                return;
            }
            if let Some(extent) = layout_extent(rects) {
                if !layout_extent_ok(extent) {
                    tracing::warn!(
                        "the remembered layout spans {}x{}, larger than one frame; skipping the restore",
                        extent.0,
                        extent.1
                    );
                    return;
                }
            }
        }
        let was_replay = std::mem::replace(&mut self.output_config_replay, true);
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            let name = output.name();
            let Some(want) = self.output_memory.get(&name).cloned() else {
                // Never seen before. Where it landed is what it goes back to.
                self.remember_output(&output);
                continue;
            };

            let geometry = self.space.output_geometry(&output).unwrap_or_default();
            let current = RememberedOutput {
                x: geometry.loc.x,
                y: geometry.loc.y,
                transform: output.current_transform(),
                scale: output.current_scale().fractional_scale(),
                mode: output.current_mode(),
            };
            if current == want {
                // Already right, which is every output that did not move. A
                // modeset for one of those is a black screen for no reason.
                continue;
            }

            tracing::info!("{name}: back to {},{} {:?}", want.x, want.y, want.transform);
            // Only a mode this display actually advertises. The memory is kept
            // by connector name, which is the only identity a connector has
            // here, so what comes back on a port is not necessarily the panel
            // that left it — and asking a different monitor for the old one's
            // modeline is a custom mode it may well refuse.
            let mode = want.mode.filter(|mode| {
                output.modes().into_iter().any(|candidate| {
                    candidate.size == mode.size && candidate.refresh == mode.refresh
                })
            });
            let request = viewport_ipc::request::OutputConfigure {
                name: name.clone(),
                enabled: None,
                mode: mode.map(|mode| viewport_ipc::request::ModeRequest {
                    width: mode.size.w,
                    height: mode.size.h,
                    refresh: mode.refresh,
                }),
                scale: Some(want.scale),
                transform: Some(crate::apply::from_smithay_transform(want.transform)),
                adaptive_sync: None,
                vrr: None,
                mirror: None,
                x: Some(want.x),
                y: Some(want.y),
            };
            crate::apply::apply(self, viewport_ipc::Request::OutputConfigure(request));
        }
        self.output_config_replay = was_replay;
    }

    /// Apply the config file's `outputs` block, once the outputs exist.
    ///
    /// Through the same path `output.configure` takes, so the file and the
    /// shell cannot disagree about what a mode change means — and so a
    /// rejected mode is reported the same way whichever asked for it.
    ///
    /// Called after connectors come up rather than at load: an output that is
    /// not plugged in has nothing to configure, and one plugged in later gets
    /// this again.
    pub fn apply_output_config(&mut self) {
        let outputs = std::mem::take(&mut self.output_config);
        // See `output_config_replay`: what follows is the file being put back
        // into effect, not somebody at a panel changing their mind.
        let was_replay = std::mem::replace(&mut self.output_config_replay, true);
        for (name, want) in &outputs {
            // Cloned, so the borrow of the physical head ends before the
            // requests below borrow the whole state again.
            let Some(output) = self.any_output_by_name(name) else {
                // Not plugged in. Kept, because it may be later.
                continue;
            };
            let mode = want.mode.as_deref().and_then(|text| {
                let parsed = crate::config::parse_mode(text);
                if parsed.is_none() {
                    tracing::error!("outputs.{name}.mode {text:?} is not WIDTHxHEIGHT[@RATE]");
                }
                parsed
            });
            let request = viewport_ipc::request::OutputConfigure {
                name: name.clone(),
                enabled: want.enabled,
                mode: mode.map(
                    |(width, height, refresh)| viewport_ipc::request::ModeRequest {
                        width,
                        height,
                        // Zero means "any rate at this resolution", which is what
                        // a mode string without one asks for.
                        refresh: refresh.unwrap_or(0),
                    },
                ),
                scale: want.scale,
                transform: want.transform.as_deref().and_then(|text| {
                    let parsed = parse_transform(text);
                    if parsed.is_none() {
                        // Said like the neighbours say it: a name this does not
                        // know is warned about with the key it came from, and
                        // `None` leaves the output's transform as it was.
                        tracing::warn!(
                            "outputs.{name}.transform {text:?} is not one of normal, 90, \
                             180, 270, flipped, flipped-90, flipped-180 or flipped-270"
                        );
                    }
                    parsed
                }),
                adaptive_sync: None,
                vrr: want.vrr,
                mirror: None,
                x: want.x,
                y: want.y,
            };

            // What the file asks for against what the head is already doing.
            // The same comparison runs inside `output.configure`, so this only
            // decides whether the request is worth sending; when it is sent for
            // a field that did change, it is applied once.
            let configure_differs =
                !crate::apply::output_configure_matches_live(self, &output, &request);
            // The first request for a head is not a no-op however exactly it
            // matches: it is what tells the shell and output-management clients
            // the head is there, and what asks for its first frame.
            let first_application = !self.output_configure_applied.contains(name);
            let hdr_differs = want.hdr.is_some_and(|hdr| self.hdr_enabled(name) != hdr);

            if first_application || configure_differs {
                tracing::info!("configuring {name} from the config file");
                crate::apply::apply(self, viewport_ipc::Request::OutputConfigure(request));
            }

            // HDR is its own message, because turning it on is a colour change
            // rather than a mode change and the two are answered differently.
            // Sent when it differs, or on the first application — an unchanged
            // screen must not pay for the two atomic commits a `set_hdr` costs.
            if let Some(hdr) = want.hdr {
                if first_application || hdr_differs {
                    crate::apply::apply(
                        self,
                        viewport_ipc::Request::OutputHdr {
                            name: Some(name.clone()),
                            enabled: Some(hdr),
                        },
                    );
                }
            }

            // The monitor profile's calibration ramp, if the file has one.
            // Loaded here rather than where the output is created so a reload
            // picks up an edited profile — including a reload that changed
            // nothing else, which is why this is outside the no-op checks above.
            // A reload that stops naming the `icc` key unloads the profile
            // that was there: the ramp and the cube were loaded on the file's
            // word, and leaving them in place would keep a calibration the
            // configuration no longer asks for — re-applied on every VT
            // restore — with nothing in the file left to say why. The
            // unplug path's twin in `output_removed` reaps a head's profile
            // with the head; this is the same reap for the key's removal.
            //
            // Unchanged files are skipped inside `load_output_icc` (it
            // compares the bytes against what it last applied), so a reload
            // that touched some other key does not re-read, re-parse and
            // re-bake a profile that did not change.
            match want.icc.as_deref() {
                Some(icc) => self.load_output_icc(name, icc),
                None => self.unload_output_icc(name),
            }
        }
        // Topology after every head's own mode/scale/transform. HashMap order
        // must not decide whether two eventually matching heads compare equal.
        for (name, want) in &outputs {
            let Some(source) = want.mirror.clone() else {
                continue;
            };
            if self.any_output_by_name(name).is_none() {
                continue;
            }
            if self.output_mirrors.get(name).map(String::as_str) == Some(source.as_str()) {
                // Already scanning out of that source. `configure_mirror`
                // would skip rebuilding the sink's global too, but skipping it
                // here avoids the request altogether.
                continue;
            }
            crate::apply::apply(
                self,
                viewport_ipc::Request::OutputConfigure(viewport_ipc::request::OutputConfigure {
                    name: name.clone(),
                    enabled: None,
                    mode: None,
                    scale: None,
                    transform: None,
                    adaptive_sync: None,
                    vrr: None,
                    mirror: Some(source),
                    x: None,
                    y: None,
                }),
            );
        }
        // An output that has just been configured — plugged in, woken, or
        // restored from the file — may be at a scale the shapes were never
        // loaded for. Before the next frame asks for one.
        self.preload_cursors();
        self.output_config_replay = was_replay;
        self.output_config = outputs;
    }

    /// What an output should show, worked out without a renderer.
    ///
    /// Everything the backend would otherwise have to reach into this state
    /// for while its renderer is borrowed. The two backends share it, which is
    /// what stops the nested one drifting into showing something different
    /// from the real thing.
    /// The region one output is showing while the magnifier is on.
    ///
    /// `None` for every output but the one the pointer is on, and for all of
    /// them when the magnifier is off. Only one output is magnified because
    /// the region follows the pointer and the pointer is on one screen at a
    /// time — see the header of [`crate::magnify`] for why the alternatives
    /// are each wrong in their own way.
    ///
    /// One definition, consulted by both halves: the renderer asks it what to
    /// draw and the touch path asks it what a spot on the glass is over, and
    /// if those two ever answered differently a finger would land somewhere
    /// other than where it was put.
    ///
    /// The rule itself is [`crate::magnify::view_for`], so it can be tested
    /// without a compositor; this only supplies the live pointer.
    pub fn magnified_view(&self, output: Rectangle<i32, Logical>) -> Option<crate::magnify::View> {
        crate::magnify::view_for(&self.magnifier, output, self.pointer_location())
    }

    /// Where the seat's pointer is, if there is one.
    fn pointer_location(&self) -> Option<Point<f64, Logical>> {
        self.seat
            .get_pointer()
            .map(|pointer| pointer.current_location())
    }

    /// What is under a place on the glass.
    ///
    /// For input that names a *position on the panel* rather than a movement:
    /// a touchscreen and a tablet in absolute mode (`input::tablet_touch`),
    /// and a libei client's absolute pointer and touch (`libei`) — the remote
    /// ones for the same reason, because the operator is looking at the
    /// picture being captured and clicks where the content appears. Under
    /// magnification the panel is showing a blown-up piece of the layout, so
    /// the layout point a finger is on is not the one the fraction it reported
    /// scales to.
    ///
    /// These are the only callers there are, and a relative mouse must never
    /// become one. A mouse reports how far it moved, and how far the cursor
    /// moves is not affected by what the screen is doing with the picture —
    /// putting a mouse through this would divide its every movement by the
    /// zoom, which is a pointer that crawls. See the header of
    /// [`crate::magnify`].
    ///
    /// The output selection is [`crate::magnify::glass_to_content`]; this only
    /// supplies the live geometries and the pointer.
    pub fn glass_to_content(&self, at: Point<f64, Logical>) -> Point<f64, Logical> {
        let outputs = self
            .space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output));
        crate::magnify::glass_to_content(&self.magnifier, outputs, self.pointer_location(), at)
    }
}

/// Whether the Xwayland on PATH knows `-enable-ei-portal`.
///
/// The switch that turns on XTEST-through-the-portal, and the only way to
/// find out is to ask the binary: there is no version in the protocol, the
/// option appeared in 23.2 alongside the libei support and a build can leave
/// that support out, and the cost of guessing wrong is not a missing feature
/// but a session with no X11 at all — a server does not ignore an option it
/// does not know, it exits.
///
/// `-help` prints the option list and leaves; both streams are read because
/// which one it prints on is the server's business. A binary that cannot be
/// run at all answers false, which is also what a compositor with no
/// Xwayland wants: nothing to pass arguments to.
fn xwayland_supports_ei_portal() -> bool {
    let listed = |out: std::process::Output| {
        String::from_utf8_lossy(&[out.stdout.as_slice(), out.stderr.as_slice()].concat())
            .contains("-enable-ei-portal")
    };
    match std::process::Command::new("Xwayland").arg("-help").output() {
        Ok(out) => listed(out),
        Err(_) => false,
    }
}

impl ViewportState {
    /// Start Xwayland, so X11 applications can connect.
    ///
    /// Lazily is tempting — a session with no X client never needs it — but an
    /// X program started from a menu should just work, which it does because
    /// everything spawned on this compositor's behalf is told `DISPLAY`
    /// outright; see [`Self::child_display_env`].
    pub fn start_xwayland(&mut self, loop_handle: &LoopHandle<'static, Self>) {
        use smithay::xwayland::{XWayland, XWaylandEvent};

        // What X11 clients are told about this desk's density, if anything.
        // Absent from the config file this is 1, which is what every X11
        // client here has always got: a buffer of logical pixels that the
        // compositor magnifies onto whatever the panel is. See
        // `docs/protocols.md` for why that is the default and what the cost
        // of the alternative is.
        //
        // Both sources of scale, because neither alone is complete when this
        // runs: the backend is up so the live outputs exist, but an output
        // that is switched off is not in the space, and on a first start the
        // config file's block has been applied to outputs that may not have
        // arrived. Taking the largest of the union is the whole policy —
        // `pick_xwayland_scale`, which is where the mixed-DPI case is argued.
        let scale = crate::config::pick_xwayland_scale(
            self.xwayland_scale,
            self.space
                .outputs()
                .map(|output| output.current_scale().fractional_scale())
                .chain(
                    self.output_config
                        .values()
                        .filter_map(|output| output.scale),
                ),
        );

        // Xwayland's own environment, which is not this process's and not a
        // spawned child's either — it is the one process for which an X11
        // cursor size is the right thing to say. `child_display_env` cannot
        // carry this: it goes to everything the compositor launches, and
        // whether a launched program will turn out to be an X11 client or a
        // Wayland one is not knowable from here. XCURSOR_SIZE handed to a
        // Wayland client that already scales its own cursor is a pointer at
        // twice the size on the same screen.
        //
        // Sized up with the scale for the same reason the windows are: with a
        // client scale of 2 the X server's pixels are half a logical pixel
        // each, so the 24-pixel cursor an X client loads is a 12-pixel cursor
        // on screen unless it is asked for at 48.
        let mut envs: Vec<(String, String)> = Vec::new();
        // The DPI Xwayland reports on its screen, which is what the toolkits
        // that never learned about window scaling read — Qt 6, Chromium, and
        // anything using Xft directly. 96 is X11's canonical density and the
        // number every toolkit falls back to, so the scaled desk is a whole
        // multiple of it.
        let mut extra_args: Vec<String> = Vec::new();
        if scale > 1 {
            envs.push((
                "XCURSOR_THEME".to_owned(),
                self.cursor_theme.name().to_owned(),
            ));
            envs.push((
                "XCURSOR_SIZE".to_owned(),
                (self.cursor_theme.size() * scale).to_string(),
            ));
            extra_args.push("-dpi".to_owned());
            extra_args.push((96 * scale).to_string());
        }

        // XTEST through the Remote Desktop portal.
        //
        // X clients have emulated input with XTEST for forty years, and on
        // Wayland none of it went anywhere: a synthetic event was delivered to
        // X clients and to no compositor, because a rootless Xwayland has no
        // path back. That is Steam Input's desktop layout, xdotool, and every
        // one of the tools people already use. Since Xwayland 23.2 the server
        // can translate XTEST into libei events and negotiate them through
        // `org.freedesktop.portal.RemoteDesktop`, which this compositor
        // implements — so the events arrive here as real input, behind this
        // compositor's own consent dialogue, and nothing about the client
        // changes.
        //
        // It is off unless asked for, and the asking is a command-line switch.
        // Offered only when the server on PATH advertises it: an older
        // Xwayland does not ignore an unknown option, it refuses to start, and
        // losing X11 support entirely is a much worse outcome than a session
        // where XTEST stays local.
        if xwayland_supports_ei_portal() {
            extra_args.push("-enable-ei-portal".to_owned());
        }

        // The session bus, or the XTEST handshake cannot start.
        //
        // Xwayland reaches this compositor's consent portal over D-Bus:
        // liboeffis asks `org.freedesktop.portal.RemoteDesktop` for an input
        // session before a single emulated event is sent. smithay hands
        // Xwayland a cleared environment — PATH and XDG_RUNTIME_DIR and
        // nothing else — so without the bus address here the connection
        // attempt has nowhere to go, and it fails on Xwayland's side of a
        // `/dev/null` stderr: XTEST keeps working locally and silently, which
        // is exactly the old behaviour this is meant to replace.
        //
        // Read here rather than at startup: this is the address of the bus
        // this process is on, whatever it is.
        if let Some(address) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
            envs.push((
                "DBUS_SESSION_BUS_ADDRESS".to_owned(),
                address.to_string_lossy().into_owned(),
            ));
        }

        let (xwayland, client) = match XWayland::spawn(
            &self.display_handle,
            None,
            envs,
            extra_args,
            true,
            std::process::Stdio::null(),
            std::process::Stdio::null(),
            |_| (),
        ) {
            Ok(pair) => pair,
            // Not fatal. A compositor that will not start because Xwayland is
            // not installed is worse than one without X11 support.
            Err(e) => {
                tracing::warn!("Xwayland did not start, so X11 clients cannot connect: {e}");
                return;
            }
        };

        // The other half of the scale, and the half that makes it correct
        // rather than merely large.
        //
        // A client scale is an extra mapping between this compositor's
        // logical coordinates and one client's: at 2 the X server is told its
        // outputs are twice as many pixels across, and everything it sends
        // back — buffers, surface positions, the window geometry the X11
        // window manager reads — is divided by two on the way in. So an X
        // client that draws its 800x600 window at 2x makes a 1600x1200 buffer
        // on a 1600x1200 X screen, and lands on the desk as 800x600 logical
        // pixels with four times the detail. Without this the same client
        // would simply be twice the size it asked to be, which is what
        // setting GDK_SCALE by hand on an unpatched compositor does and why
        // that advice comes with a patched Xwayland attached.
        //
        // Set before the event loop turns, which is what makes it safe: the
        // server is a process that has not connected yet, and no output has
        // been sent to it at the old scale.
        let scale = if scale > 1 {
            match client.get_data::<smithay::xwayland::XWaylandClientData>() {
                Some(data) => {
                    data.compositor_state.set_client_scale(scale as f64);
                    tracing::info!(
                        "X11 clients are scaled {scale}x (xwayland.scale is {})",
                        self.xwayland_scale.as_str()
                    );
                    scale
                }
                // Nothing to do but say so, and stand the whole thing down
                // together: telling every toolkit to draw at 2x while the
                // surfaces are still measured at 1x is the one combination
                // that is actively wrong, and it is wrong by a factor of two
                // in the direction of "nothing fits on the screen".
                None => {
                    tracing::error!(
                        "the Xwayland client carries no compositor state, so it cannot be \
                         scaled; X11 clients stay at 1x"
                    );
                    1
                }
            }
        } else {
            scale
        };

        let display_handle = self.display_handle.clone();
        let handle = loop_handle.clone();
        let inserted = loop_handle.insert_source(xwayland, move |event, _, state| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
            } => {
                match X11Wm::start_wm(handle.clone(), &display_handle, x11_socket, client.clone()) {
                    Ok(mut wm) => {
                        // The half of the scale that the clients themselves
                        // have to act on. The compositor has made the X screen
                        // bigger in X pixels; nothing yet has told anything
                        // drawing on it to use them, and an application that
                        // is not told comes out crisp and half the size.
                        //
                        // XSETTINGS rather than the environment, and not only
                        // because writing environ behind the worker threads is
                        // the hazard `child_display_env` exists to avoid:
                        // GDK_SCALE reaches a program this compositor spawned
                        // and nothing started from a terminal, an ssh session
                        // or a systemd unit, while a setting on the X server
                        // reaches every client that ever connects to it. The
                        // three keys are the ones GNOME's settings daemon has
                        // published for a decade, which is why the toolkits
                        // read them:
                        //
                        //   Gdk/WindowScalingFactor  GTK's integer window
                        //       scale — the one that makes GTK draw more
                        //       pixels rather than larger ones.
                        //   Gdk/UnscaledDPI          the font DPI *before*
                        //       that factor, so GTK does not multiply the
                        //       text by the scale twice.
                        //   Xft/DPI                  the density everything
                        //       else reads: Qt 6, Chromium, Xft directly.
                        //
                        // Both DPI values are in 1024ths of a point, which is
                        // the unit the XSETTINGS registry defines for them.
                        //
                        // What this does not reach is written down in
                        // `docs/protocols.md`: Qt 5 without
                        // QT_AUTO_SCREEN_SCALE_FACTOR, Java, SDL games,
                        // xterm, and anything else that has no notion of a
                        // scale factor draws its 1x pixels into a screen
                        // whose pixels are now half the size, and comes out
                        // sharp and small.
                        if scale > 1 {
                            use smithay::xwayland::xwm::settings::Value;
                            let dpi = 96 * 1024;
                            let settings = [
                                (
                                    "Gdk/WindowScalingFactor".to_owned(),
                                    Value::Integer(scale as i32),
                                ),
                                ("Gdk/UnscaledDPI".to_owned(), Value::Integer(dpi)),
                                ("Xft/DPI".to_owned(), Value::Integer(dpi * scale as i32)),
                            ];
                            if let Err(e) = wm.set_xsettings(settings.into_iter()) {
                                // Not fatal, and worth saying loudly: the
                                // screen is already scaled at this point, so
                                // a failure here is the crisp-and-small case
                                // for every client rather than for the few
                                // that cannot scale.
                                tracing::warn!(
                                    "the X settings could not be published, so X11 clients \
                                     will not know to draw at {scale}x: {e}"
                                );
                            }
                        }
                        state.xwm = Some(wm);
                        state.xdisplay = Some(display_number);
                        // The selection nobody could hear about yet: anything
                        // copied before this moment reached the `xwm`-is-absent
                        // path and was never sent to the X server. Said again
                        // now, before any X client can connect and paste.
                        state.announce_selection_to_xwayland();
                        // Not written into the process environment. This runs
                        // on the event loop with every worker thread — tray,
                        // status, notifications, the bus — already live, and
                        // `setenv` against a concurrent `getenv` is undefined
                        // (see the cursor block in `apply_config`, which used
                        // to do exactly that). Children are handed DISPLAY
                        // explicitly instead: `child_display_env`.
                        tracing::info!("Xwayland ready on :{display_number}");
                    }
                    Err(e) => tracing::error!("could not attach the X11 window manager: {e}"),
                }
            }
            XWaylandEvent::Error => {
                tracing::warn!("Xwayland crashed on startup; X11 clients cannot connect");
            }
        });
        if let Err(e) = inserted {
            tracing::error!("inserting the Xwayland source: {e}");
        }
    }

    /// Tell a window manager that has just started what the session already
    /// offers.
    ///
    /// Xwayland arrives after the session does — it is spawned at startup and
    /// reports Ready once it has connected — so a selection made in that first
    /// moment has nobody to be handed to: `SelectionHandler::new_selection`
    /// and `offer_clipboard` both find `xwm` still `None`, and the X11
    /// selection is left owned by nobody. Nothing sends it afterwards, so
    /// every X11 application pastes nothing at all until something else is
    /// copied. Replaying the offers recorded in [`Self::selection_offers`] is
    /// that second announcement: the new window manager becomes the X11
    /// selection owner with the same mime types, and an X client's paste is
    /// forwarded to the Wayland source exactly as it is for a copy made a
    /// moment later.
    ///
    /// Nothing is replayed for a target nothing is offering, or for a
    /// selection an X client owns — see `handlers::selection::announceable`
    /// for why the second is not the compositor's to say again.
    pub fn announce_selection_to_xwayland(&mut self) {
        use smithay::wayland::selection::data_device::current_data_device_selection_userdata;
        use smithay::wayland::selection::primary_selection::current_primary_selection_userdata;
        use smithay::wayland::selection::SelectionTarget;

        if self.xwm.is_none() {
            return;
        }
        for ty in [SelectionTarget::Clipboard, SelectionTarget::Primary] {
            let holder = match ty {
                SelectionTarget::Clipboard => {
                    let owner = current_data_device_selection_userdata(&self.seat);
                    crate::clipboard::Holder::of(owner.as_deref())
                }
                SelectionTarget::Primary => {
                    let owner = current_primary_selection_userdata(&self.seat);
                    crate::clipboard::Holder::of(owner.as_deref())
                }
            };
            if !crate::handlers::selection::announceable(holder) {
                continue;
            }
            let Some(mimes) = self.selection_offers.of(ty) else {
                continue;
            };
            let mimes = mimes.to_vec();
            let Some(xwm) = self.xwm.as_mut() else { return };
            if let Err(e) = xwm.new_selection(ty, Some(mimes)) {
                tracing::warn!("could not hand the selection to Xwayland: {e}");
            }
        }
        // Buffered announcements, like every other: deliver them now or the
        // replay waits for unrelated X traffic to reach the server.
        self.deliver_xwayland_selection();
    }

    /// The libinput settings that apply to a device, by its config identifier.
    ///
    /// The same merge the backend uses when it configures a device: the `*`
    /// entry first, then the exact one. The pointer axis path needs it for the
    /// settings libinput cannot carry on the device itself — a scroll factor
    /// is applied to the events, not programmed into the device.
    pub fn input_config_for(&self, identifier: &str) -> crate::config::InputConfig {
        crate::udev::merged_input_config(&self.input_config, identifier)
    }

    /// The environment a spawned child needs that it cannot inherit.
    ///
    /// DISPLAY, when Xwayland is up. It used to be written into this process's
    /// environment when Xwayland reported ready — `setenv` on a live process,
    /// against every worker thread that might be mid-`getenv`, which is the
    /// hazard the cursor theme reload was stripped of the same way. The child
    /// is told here instead, the way the launcher's token and cursor pair
    /// already are.
    ///
    /// The config file's `env` rides along for the same reason: the process
    /// environment is set once at startup and must not be written again once
    /// threads exist, so a value changed on reload is handed to the next child
    /// here. DISPLAY comes last so a stray `env.DISPLAY` cannot point a child
    /// at the wrong X server.
    pub fn child_display_env(&self) -> Vec<(String, String)> {
        let mut env = self.session_env.clone();
        if let Some(number) = self.xdisplay {
            env.push(("DISPLAY".to_owned(), format!(":{number}")));
        }
        env
    }

    /// The output a new window should be told it is on.
    pub fn output_for_new_view(&self) -> String {
        let mapped: Vec<String> = self.space.outputs().map(|output| output.name()).collect();
        new_view_output(self.active_output.as_deref(), &mapped)
    }

    pub fn output_by_name(&self, name: &str) -> Option<Output> {
        self.space.outputs().find(|o| o.name() == name).cloned()
    }

    /// The same, including outputs that are switched off.
    ///
    /// A disabled output is unmapped from the space — the shell places windows
    /// from the layout, and a monitor that is off has no place in it — so it
    /// cannot be found by looking there. Everything that configures an output
    /// has to use this instead, or turning one back on names a monitor the
    /// compositor insists is gone.
    pub fn any_output_by_name(&self, name: &str) -> Option<Output> {
        if let Some(output) = self.output_by_name(name) {
            return Some(output);
        }
        self.udev
            .as_ref()
            .and_then(|udev| {
                udev.surfaces()
                    .find(|surface| surface.output.name() == name)
                    .map(|surface| surface.output.clone())
            })
            .or_else(|| {
                self.headless
                    .as_ref()
                    .and_then(|headless| headless.outputs.get(name).cloned())
            })
    }

    /// Announce every mapped window, as a replay.
    ///
    /// This is how a shell that reloaded rebuilds its tree: the windows are not
    /// new, so `replay` is set and the shell restores them into the slots they
    /// left rather than appending them wherever there is room.
    pub fn notify_views(&mut self) {
        for (event, fullscreen) in self.view_replay_events() {
            self.notify(&event);
            if let Some(id) = fullscreen {
                self.notify_fullscreen(id, true);
            }
        }
    }

    /// The replay `notify_views` broadcasts: one `view.added` per mapped
    /// window, with the id of the one whose fullscreen state also has to be
    /// replayed.
    ///
    /// Where each window actually is, not where the next one would go. This
    /// sent `output_for_new_view()` — one answer, the active output, for every
    /// window in the list — which told a rebuilding shell that everything was
    /// on whichever screen happened to be active. A window that is mapped but
    /// in no output's region falls back to that same guess, which is the case
    /// the old answer was already the only one for.
    ///
    /// `view.query`'s per-asker snapshot is built in `apply::snapshot_views`
    /// so it can carry the trusted-only `rect`/`pid` and be diffed by `seq`;
    /// this broadcast stays free of both.
    fn view_replay_events(&self) -> Vec<(Event, Option<u32>)> {
        let fallback = self.output_for_new_view();
        self.views
            .iter()
            .filter(|v| v.mapped)
            .map(|v| {
                let output = self
                    .space
                    .outputs_for_element(&v.window)
                    .first()
                    .map(|o| o.name())
                    .unwrap_or_else(|| fallback.clone());
                // Whose dialog this is, resolved against the same list being
                // walked — a reloading shell rebuilds its layout from these
                // and needs the parent links as much as a live one does.
                (
                    Event::ViewAdded(v.added(
                        output,
                        true,
                        self.views.parent_id_of(v),
                        self.views.ancestor_ids_of(v),
                    )),
                    v.wants_fullscreen().then_some(v.id),
                )
            })
            .collect()
    }

    /// The `config` event as it currently stands.
    ///
    /// Shared by the broadcast below and by the answer to `view.query`, so a
    /// query and a config change describe the same thing.
    ///
    /// logo and tutorial are true there — "the empty desktop explains
    /// itself until told not to". Sending false is not a smaller default,
    /// it sets no-logo and no-tutorial on the document, and on a desktop
    /// with no windows those two are the only things there are to draw. It
    /// leaves the wallpaper and nothing else, which is what three runs of
    /// "the right display is grey" actually were.
    ///
    /// The keymap as it actually stands, rather than as anything is
    /// assumed to be. A few chords exist only in one layout and a config
    /// file may add or shadow any of them, so this is the one place that
    /// knows — and the shell showing a list of its own would be describing
    /// a keyboard nobody has.
    pub fn config_event(&self) -> Event {
        let mut config = self.config.clone();
        config.binds = self
            .bindings
            .iter()
            .map(|binding| viewport_ipc::event::Bind {
                chord: binding.chord(),
                action: binding.action_text(),
                mode: binding.mode.clone(),
                description: binding.description.clone(),
            })
            .collect();
        // The live extension policy, not a stale copy: `config.extensions`
        // mutates `extensions_policy`/`extensions_hot_reload` directly and
        // nothing else writes `config.extensions`, so stamping it here is
        // what makes a runtime disable visible to the panel — and, once
        // `config.save` is asked, durable.
        config.extensions = Some(viewport_ipc::event::Extensions {
            enabled: Some(self.extensions_policy.enabled),
            hot_reload: Some(self.extensions_hot_reload),
            enable: Some(self.extensions_policy.enable.clone()),
            disable: Some(self.extensions_policy.disable.clone()),
        });
        Event::Config(Box::new(config))
    }

    pub fn notify_config(&mut self) {
        let event = self.config_event();
        self.notify(&event);
    }

    /// Broadcast the full active user shell extensions list (`extensions.list`).
    pub fn notify_extensions_list(&mut self) {
        let event = Event::ExtensionsList {
            extensions: self.shell_extensions.clone(),
        };
        self.notify(&event);
    }

    /// Re-scan configured user shell extension directories and broadcast
    /// `extensions.changed` if anything was added, edited, removed, or when
    /// `always_notify` is true (e.g. an explicit `extensions.reload` request).
    pub fn sync_shell_extensions(&mut self, force_id: Option<&str>, always_notify: bool) {
        let force_gen = if always_notify {
            self.extensions_reload_gen
        } else {
            0
        };
        let next = crate::extensions::discover(
            &self.extensions_dirs,
            &self.extensions_policy,
            force_gen,
            force_id,
        );
        let (changed, removed) = crate::extensions::diff(&self.shell_extensions, &next);
        let any_delta = !changed.is_empty() || !removed.is_empty();
        self.shell_extensions = next;
        if any_delta || always_notify {
            tracing::info!(
                "shell extensions updated: {} active, {} changed, {} removed",
                self.shell_extensions.len(),
                changed.len(),
                removed.len()
            );
            let event = Event::ExtensionsChanged {
                extensions: self.shell_extensions.clone(),
                changed,
                removed,
            };
            self.notify(&event);
        }
    }
}

/// The output a new window belongs on: the one the shell called active, while
/// it is still mapped, and the first mapped output otherwise.
///
/// `active_output` is what the shell last said was active. Disabling that head
/// — or a shell update naming a monitor that is gone — leaves the field naming
/// an output that is no longer in the space, and `output_infos` would even
/// report it active; new windows must not be aimed there. `output_removed`
/// repairs the field when a head goes away, and this is the floor for the
/// paths where it is only switched off.
fn new_view_output(active: Option<&str>, mapped: &[String]) -> String {
    active
        .filter(|name| mapped.iter().any(|output| output == name))
        .map(str::to_owned)
        .unwrap_or_else(|| mapped.first().cloned().unwrap_or_default())
}

impl ViewportState {
    pub fn notify_output_layout(&mut self) {
        self.notify_output_layout_to(None);
    }

    /// The layout as it really is, to the one client that asked.
    ///
    /// A query answers the asker and reconciles nothing. The notify path
    /// above is for a layout that *changed*: it resyncs shells, wallpaper
    /// terminals and capture zones before it announces, and a question must
    /// not do that — an untrusted caller could loop it, the same reason
    /// `session.query` is privileged. Client zero is in-process and has no
    /// entry in the socket's client map, so `send_to` drops the answer,
    /// which is right: nothing in-process asks.
    pub fn answer_output_layout(&mut self, client: u64) {
        let event = Event::OutputLayout {
            outputs: self.output_infos(None),
        };
        self.ipc.send_to(client, &event);
    }

    /// The same, as one page sees it.
    ///
    /// `region` names a page's rectangle: only the screens it covers are
    /// listed, and their positions are relative to its own top-left. That is
    /// the layout the page can act on — it draws in its own document, and a
    /// screen it does not cover is one it must not place a window on.
    ///
    /// `None` is the layout as it really is, which is what a script on the
    /// control socket asked for and what a desktop spanning every screen sees
    /// anyway.
    fn output_infos(&self, region: Option<Rectangle<i32, Logical>>) -> Vec<OutputInfo> {
        let origin = region.map(|region| region.loc).unwrap_or_default();
        self.physical_outputs()
            .into_iter()
            .filter(|output| {
                let scene = self.mirror_source(output);
                match (region, self.space.output_geometry(&scene)) {
                    (Some(region), Some(geometry)) => geometry.overlaps(region),
                    (Some(_), None) => true,
                    _ => true,
                }
            })
            .map(|output| {
                let scene = self.mirror_source(&output);
                let geometry = self.space.output_geometry(&scene).unwrap_or_else(|| {
                    // Ceiling, as `logical_size` computes it and as
                    // `Space::output_geometry` will place this head when it
                    // is mapped: at a fractional scale the rounded size
                    // disagrees with the rectangle the layout ends up using
                    // by a pixel (1920 at 1.75 is 1098 logical, not 1097).
                    let size = output
                        .current_mode()
                        .and_then(|mode| {
                            crate::output_management::logical_size(
                                mode.size,
                                output.current_transform(),
                                output.current_scale().fractional_scale(),
                            )
                        })
                        .unwrap_or_default();
                    Rectangle::new(Point::default(), size)
                });
                let usable = self
                    .space
                    .output_geometry(&scene)
                    .map(|_| self.usable_area(&scene))
                    .unwrap_or(geometry);
                let props = output.physical_properties();
                let current = output.current_mode();
                let physical_size = props.size;
                let physical_dimensions = (physical_size.w > 0 && physical_size.h > 0)
                    .then_some((physical_size.w, physical_size.h));
                OutputInfo {
                    name: output.name(),
                    // Never null: the shell concatenates these without
                    // guarding (`src/ipc.c:704`).
                    make: props.make,
                    model: props.model,
                    serial: String::new(),
                    physical_width_mm: physical_dimensions.map(|size| size.0),
                    physical_height_mm: physical_dimensions.map(|size| size.1),
                    enabled: self.output_is_enabled(&output),
                    role: if self.output_mirrors.contains_key(&output.name()) {
                        viewport_ipc::event::OutputRole::MirrorSink
                    } else if self
                        .output_mirrors
                        .values()
                        .any(|source| source == &output.name())
                    {
                        viewport_ipc::event::OutputRole::MirrorSource
                    } else {
                        viewport_ipc::event::OutputRole::Desktop
                    },
                    mirror_source: self.output_mirrors.get(&output.name()).cloned(),
                    vrr: self.configured_vrr(&output.name()),
                    vrr_effective: *self
                        .output_vrr_effective
                        .get(&output.name())
                        .unwrap_or(&false),
                    // The shell owns this — it tracks the pointer and keyboard
                    // focus, and tells the compositor. Reporting it back is
                    // what lets anything else ask which screen the user is on:
                    // a screenshot tool otherwise has to guess, and guessing
                    // over two monitors means capturing both.
                    active: self.active_output.as_deref() == Some(output.name().as_str())
                        && !self.output_mirrors.contains_key(&output.name()),
                    x: geometry.loc.x - origin.x,
                    y: geometry.loc.y - origin.y,
                    width: geometry.size.w,
                    height: geometry.size.h,
                    // What is left after exclusive zones. A bar that reserved
                    // the top of the screen has taken that space away from the
                    // shell, which is the only thing that places windows.
                    usable_x: usable.loc.x - origin.x,
                    usable_y: usable.loc.y - origin.y,
                    usable_width: usable.size.w,
                    usable_height: usable.size.h,
                    hdr: self.hdr_enabled(&output.name()),
                    hdr_capable: self.hdr_capable(&output.name()),
                    scale: output.current_scale().fractional_scale(),
                    transform: crate::apply::from_smithay_transform(output.current_transform()),
                    modes: output
                        .modes()
                        .into_iter()
                        .map(|mode| viewport_ipc::event::Mode {
                            width: mode.size.w,
                            height: mode.size.h,
                            refresh: mode.refresh,
                            preferred: output.preferred_mode() == Some(mode),
                            current: current == Some(mode),
                        })
                        .collect(),
                }
            })
            .collect()
    }

    /// Tell everything that lays windows out what the screens are.
    ///
    /// `only` narrows it to one page, for a page that has just started and has
    /// been told nothing yet. `None` tells all of them, and everything else on
    /// the socket.
    pub fn notify_output_layout_to(&mut self, only: Option<usize>) {
        if only.is_none() {
            self.refresh_input_capture_zones();
        }
        // The shell is one buffer across the whole layout, so a change to the
        // layout is a change to its size. Without this it keeps whatever size
        // it had when it started: a monitor plugged in later, or a nested
        // window resized, leaves the rest of the screen on the clear colour.
        #[cfg(feature = "wpe")]
        self.resize_shell();
        // The same thing for the shell that is a client: it is configured to
        // the layout rather than to an output, so the layout changing is the
        // only thing that resizes it. And a monitor that was just plugged in
        // is an output the shell has not entered.
        //
        // A monitor arriving or leaving can change how many pages there are,
        // not only how big they are: a `--url` session on one screen runs the
        // page as the desktop, and the same session on two runs the page on the
        // first and the shipped desktop on the second. This starts and stops
        // them to match, and configures whatever is left running.
        self.sync_shell_processes();
        self.configure_client_shell();
        self.announce_shell_outputs();
        // And the wallpaper terminals. Unlike the shell there is one per
        // monitor, so a layout change is three things: a screen that has gone
        // takes its terminal with it, a screen that has arrived gets one, and
        // a screen that changed mode has to be told its new size.
        self.prune_background_terminals();
        self.start_background_process();
        self.configure_background();
        self.announce_background_outputs();

        // Each page hears about its own screens, in its own coordinates.
        //
        // A desktop confined to the second monitor must not be told the first
        // one exists: it would lay a window out on a screen it does not cover,
        // and the window would land on top of whatever page does cover it. And
        // the positions have to be the page's own, because that is the only
        // frame of reference its document has.
        let regions: Vec<(usize, Rectangle<i32, Logical>)> = self
            .shell_clients
            .iter()
            .enumerate()
            .filter(|(at, _)| only.is_none_or(|only| only == *at))
            .map(|(at, shell)| (at, shell.region))
            .collect();
        for (at, region) in regions {
            let outputs = self.output_infos(Some(region));
            let Some(pid) = self.shell_clients.get(at).and_then(|shell| shell.pid()) else {
                continue;
            };
            tracing::debug!(
                "shell {at}: its screens are {}",
                outputs
                    .iter()
                    .map(|o| format!("{} {}x{}{:+}{:+}", o.name, o.width, o.height, o.x, o.y))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let event = Event::OutputLayout { outputs };
            let Some(client) = self.ipc.client_for_pid(pid) else {
                // It has not connected to the control socket yet. The one it
                // makes on startup asks for this itself; see `ipc_dispatch`.
                continue;
            };
            self.ipc.send_to(client, &event);
        }
        #[cfg(feature = "wpe")]
        {
            let regions: Vec<(usize, Rectangle<i32, Logical>)> = self
                .shells
                .iter()
                .enumerate()
                .filter(|(at, _)| only.is_none_or(|only| only == *at))
                .map(|(at, page)| (at, page.region))
                .collect();
            for (at, region) in regions {
                let event = Event::OutputLayout {
                    outputs: self.output_infos(Some(region)),
                };
                if let Some(page) = self.shells.get(at) {
                    if let Err(e) = page.engine.post(&event) {
                        tracing::warn!("could not post the output layout to shell {at}: {e:#}");
                    }
                }
            }
        }

        if only.is_some() {
            return;
        }
        // And the layout as it really is, to everything else on the socket: a
        // script has no page to speak in and asked about the machine.
        let event = Event::OutputLayout {
            outputs: self.output_infos(None),
        };
        let shells: Vec<i32> = self
            .shell_clients
            .iter()
            .filter_map(|shell| shell.pid())
            .collect();
        self.ipc.broadcast_except(&shells, &event);
        // A screen arriving or leaving moves windows between lists, even where
        // no rectangle changed: the windows on the monitor that went away are
        // on no list at all now.
        self.sync_foreign_outputs();
        // And a remote pointer's coordinate spaces: an output plugged in,
        // unplugged, disabled or moved is a region a connected libei client
        // is still pointing into. This is the one place every such change
        // already comes through — `map_output_at` refreshes too, but only for
        // the outputs it maps, and an unmapped one has nothing to say it
        // went. `refresh_eis_regions` itself decides whether anything
        // actually changed, so a notification about a layer surface's
        // exclusive zone replaces no devices.
        self.refresh_eis_regions();
    }

    /// Which view a toplevel object belongs to.
    pub fn view_for_toplevel(
        &self,
        toplevel: &smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
    ) -> Option<u32> {
        use smithay::reexports::wayland_server::Resource as _;
        let id = toplevel.id();
        self.views
            .iter()
            .find(|view| {
                view.window
                    .toplevel()
                    .is_some_and(|t| t.xdg_toplevel().id() == id)
            })
            .map(|view| view.id)
    }

    /// Load every shape the pointer can be given, for each output's scale.
    ///
    /// [`crate::cursor::Theme::image`] runs in the render path and a miss
    /// there is a directory walk and a PNG decode on the thread that owes the
    /// frame. The theme and the outputs are both configuration, so this runs
    /// at the moments they change — a new theme, an output appearing or
    /// reshaping — and the frame that first needs a shape finds it loaded.
    ///
    /// Deduplicated by scale: two monitors at the same scale are one set of
    /// shapes, and the load is what this exists to stop paying twice.
    pub fn preload_cursors(&mut self) {
        let mut scales: Vec<i32> = self
            .space
            .outputs()
            .map(|output| crate::cursor::render_scale(output.current_scale().fractional_scale()))
            .collect();
        scales.sort_unstable();
        scales.dedup();
        self.cursor_theme.preload(scales);
    }

    /// An output has changed shape: a new mode, a new scale, or a rotation.
    ///
    /// Two things stop describing the screen the moment that happens, and
    /// neither notices on its own.
    ///
    /// The layer map holds the output's shape from when it was last arranged,
    /// along with everything reserved against it — a bar's exclusive zone, and
    /// the area left over for windows. Rotating a monitor without re-arranging
    /// it left the usable area landscape on a portrait screen, so the shell was
    /// told the output was 1440x2560 and that windows could use 2560x1440 of
    /// it.
    ///
    /// And the damage history describes a screen that no longer exists. The
    /// framebuffers are reused between frames and only the damaged part of one
    /// is redrawn; a rotation changes every pixel while leaving the buffers the
    /// same size, so whatever the new frame did not report as damaged stayed on
    /// screen — the old landscape desktop with the new portrait one drawn over
    /// part of it, both at once. The same reset the compositor already does
    /// when it comes back from a VT switch, and for the same reason.
    ///
    /// Called from both paths that can reshape an output: the shell's
    /// `output.configure`, and wlr-output-management, which is what `wlr-randr`
    /// speaks. Putting it in one of them and not the other is how this went out
    /// fixed for a tool nobody was using and unfixed for the one being tested.
    pub fn output_reshaped(&mut self, output: &Output) {
        if let Some(loc) = self.space.output_geometry(output).map(|g| g.loc) {
            self.map_output_at(output, loc);
        }
        smithay::desktop::layer_map_for_output(output).arrange();

        if let Some(udev) = self.udev.as_mut() {
            for surface in udev.surfaces_mut() {
                if surface.output == *output {
                    surface.drm_output.reset_buffers();
                    // `pending` is not cleared here, though the VT-switch path
                    // this was taken from does clear it. There, every flip died
                    // with the session; here one is very likely in flight, and
                    // forgetting it means the compositor stops waiting for the
                    // vblank that would tell it the flip landed. What that
                    // produced was a black screen and half a million lines of
                    // "nothing to draw": rendering as fast as the loop would go
                    // and committing nothing.
                }
            }
        }
        self.needs_render = true;
        self.notify_output_layout();
        // A new scale draws the pointer at a size the theme has not been asked
        // for yet, and the frame that first asks would do the loading.
        self.preload_cursors();
        tracing::info!(
            "{}: reshaped to {:?}",
            output.name(),
            output.current_transform()
        );
    }
}

impl ViewportState {
    /// Tell the clients which one of them has focus. `NO_VIEW` means none does.
    ///
    /// Two separate things carry focus and only one of them is obvious. The
    /// keyboard focus decides where keys go. The toplevel's `activated` state
    /// decides what the window *looks* like — a toolkit greys its title bar,
    /// dims its selection and stops blinking its cursor without it — and it
    /// only reaches the client on a configure.
    ///
    /// Smithay sets that state when a window is raised with `activate`, but
    /// only into the pending configure, and a configure nobody sends is a
    /// client that never finds out. Tiling hid it: focus there arrives with a
    /// layout change, and the resize that comes with it flushes the pending
    /// state along the way. A floating window is focused where it stands — no
    /// move, no resize, nothing else to send — so it took the keys and stayed
    /// drawn as though it had not: focused and grey.
    pub fn activate_view(&mut self, id: u32) {
        let focused = self
            .views
            .get(id)
            .filter(|view| view.mapped)
            .map(|view| view.window.clone());
        // Every window, not only the two that changed. Anything else leaves a
        // window that was activated by some other path still believing it.
        let mut in_space = false;
        for window in self.space.elements() {
            let active = focused.as_ref() == Some(window);
            window.set_activated(active);
            if active {
                in_space = true;
            }
        }
        // A window focused before it is mapped — a launch, where the shell's
        // `view.focus` goes out before the `view.layout` that maps it into the
        // Space — is not in the space yet, so the loop above never reaches it
        // and its client is never told it is activated. Set the state on the
        // window directly; it sits in the pending configure and goes out with
        // the window's first layout, or with any later configure.
        if !in_space {
            if let Some(window) = focused {
                window.set_activated(true);
            }
        }
        self.send_pending_configures();
    }

    /// Start coalescing per-view configures across an IPC / shell-drain batch.
    pub fn begin_configure_batch(&mut self) {
        self.configure_batch_depth += 1;
    }

    /// End a configure batch and emit at most one configure per touched view.
    pub fn end_configure_batch(&mut self) {
        self.configure_batch_depth = self.configure_batch_depth.saturating_sub(1);
        if self.configure_batch_depth == 0 {
            let pending = std::mem::take(&mut self.pending_configure_views);
            for id in pending {
                self.flush_view_configure(id);
            }
        }
    }

    /// Queue a view configure during a batch, or flush immediately outside one.
    pub(crate) fn queue_view_configure(&mut self, id: u32) {
        if self.configure_batch_depth > 0 {
            if !self.pending_configure_views.contains(&id) {
                self.pending_configure_views.push(id);
            }
        } else {
            self.flush_view_configure(id);
        }
    }

    /// Keep `view.configured`'s size aligned when a fullscreen configure updates
    /// `pending.size` outside `view_layout`, so a later exit back to the old
    /// layout size does not skip re-configuring.
    pub(crate) fn sync_configured_size(&mut self, id: u32, width: i32, height: i32) {
        if let Some(view) = self.views.get_mut(id) {
            if let Some(configured) = view.configured.as_mut() {
                configured.0 = width;
                configured.1 = height;
            }
        }
    }

    /// Emit pending Wayland / X11 configures for `id` if it is ready.
    fn flush_view_configure(&mut self, id: u32) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if !view.mapped {
            view.pending_x11_configure = None;
            return;
        }
        let pending_x11 = view.pending_x11_configure.take();
        let window = view.window.clone();
        if let Some(toplevel) = window.toplevel() {
            if crate::shell_client::initial_configure_sent(toplevel) {
                toplevel.send_pending_configure();
            }
        }
        if let Some(rect) = pending_x11 {
            if let Some(x11) = window.x11_surface() {
                if x11.last_configure() != rect {
                    if let Err(e) = x11.configure(rect) {
                        tracing::warn!("could not configure an X11 window: {e}");
                    }
                }
            }
        }
    }

    /// Put the stack back the way the desktop is meant to look: floating
    /// windows above tiled ones.
    ///
    /// The shell owns layout and the compositor owns the stack, so this is the
    /// one stacking rule the compositor keeps for itself. A floating window is
    /// a dialog, a palette or a picture-in-picture that was deliberately put in
    /// front of the layout; behind a tiled window it is not merely hard to see
    /// but unreachable, because `Space` is what a click is tested against as
    /// well as what the renderer draws from.
    ///
    /// Focus does not enter into it. Focusing a tiled window raises that window,
    /// and without this the float it was covering goes under — so this runs
    /// after every raise rather than only after the ones that look risky.
    /// Relative order among the floats is kept: they are re-raised bottom to
    /// top, so the one in front stays in front.
    // A `Window` hashes and compares by its id and by nothing inside it, so
    // the interior mutability clippy sees through the `Arc` cannot move an
    // entry out from under the set.
    #[allow(clippy::mutable_key_type)]
    pub fn restack(&mut self) {
        // The floating windows as a set, looked up once.
        //
        // This used to ask `views.iter().any(...)` for every element in the
        // space, which is every window times every view — and it ran once per
        // `view.layout`, which is once per window per animation frame, so the
        // cost of an animation went up with the cube of the number of windows
        // on the desk.
        let floating: std::collections::HashSet<smithay::desktop::Window> = self
            .views
            .iter()
            .filter(|view| view.floating)
            .map(|view| view.window.clone())
            .collect();

        // Bottom to top, as the space holds them.
        let layers: Vec<Layer> = self
            .space
            .elements()
            .map(|window| Layer::of(window, &floating))
            .collect();

        // Nothing to do, which is the usual answer: the shell resends a
        // rectangle for every window on every frame and the stack it describes
        // is the stack that is already there. Raising each float anyway would
        // be a `Vec` shuffle inside the space per window per frame for a
        // desktop that has not changed shape since it was drawn.
        if is_layered(&layers) {
            return;
        }

        let raise: Vec<smithay::desktop::Window> = self
            .space
            .elements()
            .zip(layers.iter())
            .filter(|(_, layer)| **layer == Layer::Floating)
            .map(|(window, _)| window.clone())
            .collect();
        for window in raise {
            self.space.raise_element(&window, false);
        }

        // Above even those: an X11 menu or tooltip, which places itself and is
        // no view at all. A float raised over an open dropdown is the same bug
        // this function exists to fix, one layer up.
        //
        // Recomputed rather than reused, because the raises above moved the
        // elements the earlier pass was indexed against.
        let overrides: Vec<smithay::desktop::Window> = self
            .space
            .elements()
            .filter(|window| {
                window
                    .x11_surface()
                    .is_some_and(|x11| x11.is_override_redirect())
            })
            .cloned()
            .collect();
        for window in overrides {
            self.space.raise_element(&window, false);
        }
    }

    /// Do the work a run of `view.layout` messages left owing.
    ///
    /// The shell sends one `view.layout` per window per animation frame. The
    /// stack and the colour-management clients are owed an answer about the
    /// desktop as a whole, and eight messages in a row give the answer the
    /// first one did; the foreign-toplevel lists are owed per view, and the run
    /// recorded which views those were in `foreign_outputs_dirty`. Doing all of
    /// it here costs one restack and one `notify_surface_colour` per batch, and
    /// one `outputs_for_element` per view the batch actually touched, instead
    /// of one for every view on the desk.
    ///
    /// Called where the answer is about to be *read* rather than on a timer, so
    /// nothing can see a stale stack. See the call sites for the argument that
    /// the list of them is complete.
    pub fn settle(&mut self) {
        if std::mem::take(&mut self.needs_restack) {
            self.restack();
        }
        if std::mem::take(&mut self.needs_colour_notify) {
            self.notify_surface_colour();
        }
        let dirty = std::mem::take(&mut self.foreign_outputs_dirty);
        if !dirty.is_empty() {
            self.sync_foreign_outputs_for(&dirty);
        }
    }

    /// Pay out the frames the compositor owes a placed window.
    ///
    /// A placed window is in the space, and any frame built after that carries
    /// it — so the only way one stays invisible is that no frame is built, or
    /// that the frame which should carry it never reaches the screen. Both are
    /// silent: the shell has drawn its page and the window's frame, the
    /// placement watchdog has already stood down because the window *was*
    /// placed, and the client has nothing left to commit. The hole then shows
    /// the desktop through it until something unrelated forces a redraw, which
    /// is why this is reported as a new window that stays missing until Mod4
    /// animates the bar in.
    ///
    /// So the debt is tracked rather than assumed paid: `view.layout` records
    /// when a rectangle was placed and a submitted frame records which windows
    /// it carried. A placement the frames have not caught up with after a
    /// quarter of a second gets one warning and one forced redraw; the second
    /// stage repeats the request, and the last says whether the rectangle
    /// overlaps any output at all — which is the first question to ask, because
    /// an off-output rectangle is the shell's placement and an on-output one
    /// that never appears is the compositor's frame building.
    ///
    /// Bounded on purpose: three steps per placement and then it stops, so a
    /// window that genuinely cannot be drawn costs three log lines rather than
    /// a redraw per turn of the loop. `undrawn_pending` is recomputed here,
    /// which is what keeps the whole check off the ordinary path.
    pub fn settle_undrawn_views(&mut self) {
        // The lock screen is the only thing on the glass while it is up, so
        // nothing it hides is owed a frame; the unlock marks one.
        if self.locked {
            self.undrawn_pending = false;
            return;
        }
        // Only the DRM backend draws through `render_pass`, and only there can
        // a built frame fail to reach the screen at all; nested and headless
        // draw whatever the loop asks them to and owe nothing. A blanked screen
        // is off for the same reason, and waking it marks a redraw.
        let Some(udev) = self.udev.as_ref() else {
            self.undrawn_pending = false;
            return;
        };
        if udev.blanked {
            self.undrawn_pending = false;
            return;
        }
        let now = std::time::Instant::now();
        let ids: Vec<u32> = self.views.iter().map(|view| view.id).collect();
        let mut ask = false;
        let mut watching = false;
        for id in ids {
            let Some(view) = self.views.get(id) else {
                continue;
            };
            let (Some(placed), drawn, asks) = (view.placed_at, view.drawn_at, view.redraw_asks)
            else {
                continue;
            };
            // A frame carried this rectangle: nothing is owed.
            if drawn.is_some_and(|drawn| drawn >= placed) {
                continue;
            }
            if view.minimized || !view.visible {
                continue;
            }
            // The shell can hide a window with its crop. A column scrolled out
            // of the scrolling strip is still laid out — that is how the strip
            // works — and cropped to nothing, which is the shell saying "this
            // window is not on screen". No frame owes it one, and counting it
            // as a lost draw made every scroll that pushed a column off the
            // edge log an error about a window doing exactly what it was told.
            if view
                .clip
                .is_some_and(|clip| clip.width <= 0 || clip.height <= 0)
            {
                continue;
            }
            // Only a window the space is holding is one a frame could carry: a
            // hidden workspace unmaps its windows, and no frame owes them.
            let Some(layout) = self.space.element_geometry(&view.window) else {
                continue;
            };
            let action = undrawn_action(now, placed, drawn, asks);
            if action == UndrawnAction::Idle {
                // Still inside the grace period, or a stage is still due.
                watching |= asks < 3;
                continue;
            }
            let overlaps: Vec<String> = self
                .space
                .outputs()
                .filter_map(|output| {
                    let geometry = self.space.output_geometry(output)?;
                    geometry.overlaps(layout).then(|| {
                        format!(
                            "{} at {}x{}{:+}{:+}",
                            output.name(),
                            geometry.size.w,
                            geometry.size.h,
                            geometry.loc.x,
                            geometry.loc.y
                        )
                    })
                })
                .collect();
            // Which half the fault is in, said in the same line as the fact.
            let why = if overlaps.is_empty() {
                "the rectangle is outside every output, so no frame can carry it"
            } else {
                "the outputs overlap it, so the frame the compositor builds is not carrying it"
            };
            let rect = format!(
                "{}x{}{:+}{:+}",
                layout.size.w, layout.size.h, layout.loc.x, layout.loc.y
            );
            let waited = placed.elapsed().as_millis();
            if asks == 0 {
                tracing::warn!(
                    "view {id}: placed at {rect} and no submitted frame has carried it in {waited}ms; \
                     {why}. Asking for a redraw."
                );
                ask = true;
                watching = true;
            } else if action == UndrawnAction::AskRedraw {
                tracing::warn!(
                    "view {id}: still not carried by any submitted frame {waited}ms after it was placed \
                     at {rect}; {why}. Asking once more."
                );
                ask = true;
                watching = true;
            } else {
                tracing::error!(
                    "view {id}: giving up on a placed window after {waited}ms; placed at {rect}, \
                     {}; {why}",
                    if overlaps.is_empty() {
                        "overlapping no output".to_owned()
                    } else {
                        format!("overlapping {}", overlaps.join(", "))
                    },
                );
            }
            if let Some(view) = self.views.get_mut(id) {
                view.redraw_asks = asks.saturating_add(1);
            }
        }
        if ask {
            self.needs_render = true;
            self.arm_frame_clock();
        }
        self.undrawn_pending = watching;
    }

    /// Pay out a fade that never finished.
    ///
    /// A new window is faded in by the shell over a handful of frames: it
    /// sends `view.opacity 0`, then raises it. If the raise never arrives —
    /// a page that stopped short, a fade cancelled by a relayout that rebuilt
    /// the element under it — the window stays at zero: its frame is drawn by
    /// the shell, the window's own surfaces are not, and the desktop shows
    /// through the hole between them. That is the reported see-through window,
    /// and it is invisible to the frame watchdog because frames *do* carry it:
    /// what they carry is a fully transparent window.
    ///
    /// So a visible, placed window drawn at zero opacity gets a beat — long
    /// enough for any fade the shell actually runs — and is then drawn opaque
    /// with a warning naming how long it waited. A window the shell means to
    /// keep dim rests somewhere above zero, so there is nothing legitimate to
    /// preserve here; the alternative is a window nobody can read.
    pub fn settle_see_through_views(&mut self) {
        // While the lock screen is up, or the screens are dark, nothing is
        // being drawn and nothing can be seen through — but the debt does not
        // go away with the screen: a window left at zero before a blank is
        // still at zero when the screen comes back, and clearing the watch here
        // would be the one way to lose it. The flag stays set and this returns
        // before the scan, which is the whole cost of it while it is dark.
        if self.locked {
            return;
        }
        if self.udev.as_ref().is_some_and(|udev| udev.blanked) {
            return;
        }
        let now = std::time::Instant::now();
        let ids: Vec<u32> = self.views.iter().map(|view| view.id).collect();
        let mut pending = false;
        let mut heal = false;
        for id in ids {
            let Some(view) = self.views.get_mut(id) else {
                continue;
            };
            let drawn_empty =
                view.visible && view.placed && !view.minimized && view.opacity <= 0.001;
            if !drawn_empty {
                view.zero_opacity_at = None;
                continue;
            }
            match zero_opacity_action(view.zero_opacity_at, now) {
                ZeroOpacityAction::Start => {
                    view.zero_opacity_at = Some(now);
                    pending = true;
                }
                ZeroOpacityAction::Wait => pending = true,
                ZeroOpacityAction::Heal => {
                    let waited = view
                        .zero_opacity_at
                        .map(|at| now.saturating_duration_since(at).as_millis())
                        .unwrap_or(0);
                    tracing::warn!(
                        "view {id}: drawn see-through — its fade left it at opacity 0 for {waited}ms; \
                         drawing it opaque"
                    );
                    view.opacity = 1.0;
                    view.zero_opacity_at = None;
                    heal = true;
                }
            }
        }
        if heal {
            self.needs_render = true;
            self.arm_frame_clock();
        }
        self.see_through_pending = pending;
    }

    /// The colour cube for an output, with the token that names it.
    ///
    /// `None` for an output whose profile describes no readable display
    /// transform — matrix-and-curve or LUT — which is what leaves the
    /// parametric path in place.
    pub fn icc_cube_for(&self, name: &str) -> Option<(u64, &[[f32; 4]])> {
        self.icc_cubes
            .get(name)
            .map(|cube| (cube.token, cube.samples.as_slice()))
    }

    /// Which screens each window is on, to every foreign-toplevel client.
    ///
    /// A taskbar drawn per monitor can only put a window in its own list if it
    /// is told which list that is: `output_enter` and `output_leave` are how
    /// the wlr protocol says a move. Announce-time outputs (see
    /// `handlers/compositor.rs`) cover the window that mapped onto an
    /// arrangement that already existed; this covers everything after — the
    /// shell moving a window between screens, a monitor arriving or leaving
    /// (the windows on the one that went are on no list at all now), and the
    /// re-placement of views after an output came back.
    ///
    /// The full pass, for when the screens themselves moved: every window's
    /// answer can have changed without the shell having laid it out, so every
    /// view has to be asked. A run of `view.layout` messages takes the narrow
    /// path instead — see `settle` and `sync_foreign_outputs_for`.
    /// `set_outputs` diffs against what it last said, so an unchanged pass
    /// sends nothing.
    pub fn sync_foreign_outputs(&mut self) {
        let ids: Vec<u32> = self.views.iter().map(|view| view.id).collect();
        self.sync_foreign_outputs_for(&ids);
    }

    /// The per-view half of `sync_foreign_outputs`.
    ///
    /// `outputs_for_element` scans `space.elements` twice and collects a fresh
    /// output list per call, so the caller names the views that need asking
    /// rather than passing all of them. An id that no longer names a view is
    /// skipped: the list is filled while handling a run of `view.layout`
    /// messages, and a window can close before the next `settle`. Removing its
    /// foreign-toplevel state is the close path's job, not this one's.
    fn sync_foreign_outputs_for(&mut self, ids: &[u32]) {
        let mut updates = Vec::with_capacity(ids.len());
        for &id in ids {
            let Some(view) = self.views.get(id).filter(|view| view.mapped) else {
                // It closed or unmapped before this ran; its output list went with it.
                continue;
            };
            let window = view.window.clone();
            // Mapped is not the same as on the desk: `view.minimized` and
            // `view.visible false` both unmap a window from the `Space` without
            // closing it, which is how a workspace switch and the shell's
            // put-away take it away. The protocol has no "on no output" state —
            // a put-away window is still on the outputs it was on and says it is
            // not visible with `minimized` — and the list is what a per-monitor
            // taskbar sorts its windows by. Asking `outputs_for_element` about a
            // window the Space does not hold answers empty, which would send
            // `output_leave` for every monitor on the next layout change and drop
            // the window from every one of those taskbars until it is laid out
            // again. It keeps the list it had instead.
            if self.space.element_geometry(&window).is_none() {
                continue;
            }
            updates.push((id, self.space.outputs_for_element(&window)));
        }
        // One prune for the lot, and one scan of the changed windows' handles:
        // this runs on every layout change, and pruning per view made the
        // pass quadratic in windows times handles.
        self.foreign_management_state.sync_outputs(updates);
    }

    pub fn notify_focus(&mut self, id: u32) {
        let previous = self.focused;
        self.focused = id;

        // Every path that changes focus comes through here, including the ones
        // that only ever meant to update a list — a window closing and taking
        // focus with it, a workspace switch. Activating from here rather than
        // from each of them is what keeps the clients' idea of focus and the
        // compositor's the same.
        self.activate_view(id);

        // Outside the compositor too: a taskbar draws the focused window
        // differently, and one that is never told keeps highlighting the
        // window that had focus when it started.
        if previous != id {
            self.needs_render = true;
            let fullscreen = self.view_is_fullscreen(previous);
            let maximized = self.view_is_maximized(previous);
            let minimized = self.view_is_minimized(previous);
            self.foreign_management_state
                .set_state(previous, false, maximized, minimized, fullscreen);
        }
        let fullscreen = self.view_is_fullscreen(id);
        let maximized = self.view_is_maximized(id);
        let minimized = self.view_is_minimized(id);
        self.foreign_management_state
            .set_state(id, !minimized, maximized, minimized, fullscreen);

        let event = Event::ViewFocused { id };
        self.notify(&event);
    }

    /// Whether a window is fullscreen, as the state it was configured with
    /// says — the shell decides it, and this is where it landed.
    pub(crate) fn view_is_fullscreen(&self, id: u32) -> bool {
        self.views
            .get(id)
            .map(crate::views::View::wants_fullscreen)
            .unwrap_or(false)
    }

    pub(crate) fn view_is_maximized(&self, id: u32) -> bool {
        self.views
            .get(id)
            .map(crate::views::View::wants_maximized)
            .unwrap_or(false)
    }

    pub(crate) fn view_is_minimized(&self, id: u32) -> bool {
        self.views
            .get(id)
            .map(|view| view.minimized)
            .unwrap_or(false)
    }
}

fn blit_shm(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    pixels: &[u8],
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
    what: &str,
) -> Result<(), capture::CaptureError> {
    // The byte counts, worked out before anything is touched. A client names
    // the size it wants copied, and a hostile one names an absurd one; see
    // `shm_blit_layout`, which refuses it here rather than letting it reach
    // the copy — or an allocation upstream.
    let (want, row) = shm_blit_layout(size, pixels.len(), what)
        .map_err(capture::CaptureError::BufferConstraints)?;

    smithay::wayland::shm::with_buffer_contents_mut(buffer, |ptr, len, data| {
        if len < want || data.width < size.w || data.height < size.h {
            return Err(capture::CaptureError::BufferConstraints(format!(
                "the client's buffer is {}x{} and {what} is {}x{}",
                data.width, data.height, size.w, size.h
            )));
        }
        // The destination is the client's own — `offset` and `stride` are its
        // `create_buffer` arguments and are not trusted here. The check above
        // bounds the pixels being read, not the buffer being written to: the
        // writes below run to `offset + (rows - 1) * stride + row`, and
        // `offset` and `stride` are signed on the wire, so one that is
        // negative would wrap through `as usize` into a pointer far past the
        // mapping. Smithay's `create_buffer` validation refuses exactly those
        // today, and only 4-bytes-per-pixel formats are registered — but the
        // safety of these writes rests on neither fact, so the far edge is
        // computed and checked here before the first byte is written.
        let (offset, stride) = shm_blit_dest(data.offset, data.stride, len, row, size.h as usize)
            .map_err(capture::CaptureError::BufferConstraints)?;
        // Row by row, because the client's stride need not be the packed
        // width — and writing as though it were shears the image.
        for y in 0..size.h as usize {
            let from = &pixels[y * row..(y + 1) * row];
            // SAFETY: `ptr` points at the pool's mapping of `len` bytes and
            // stays valid for this closure (`with_buffer_contents_mut`).
            // Every write lands inside it: `shm_blit_dest` established that
            // `offset` and `stride` are non-negative, that `stride >= row`,
            // and that the last byte the last row touches — `offset +
            // (rows - 1) * stride + row` — is within `len`, all in checked
            // arithmetic; row `y` writes `row` bytes at `offset + y * stride`
            // and so ends no later than the last row does. The source is
            // `pixels`, whose `row * rows` bytes `shm_blit_layout` checked
            // before anything ran, and the two are distinct allocations.
            unsafe {
                std::ptr::copy_nonoverlapping(from.as_ptr(), ptr.add(offset + y * stride), row);
            }
        }
        Ok(())
    })
    .map_err(|e| {
        capture::CaptureError::BufferConstraints(format!(
            "the client did not give shared memory: {e}"
        ))
    })??;
    Ok(())
}

/// What one shm blit needs of its pixels: the whole frame, and one row.
///
/// In i64, because the frame's byte count is a product of three numbers that
/// each fit an i32 and their product need not — the old `(w * h * 4)` wrapped
/// in release and panicked in debug, so one client message was the difference
/// between a wrong-sized copy and a dead compositor. Sizes past what a real
/// screen asks for are refused outright, as are empty ones, and the pixels on
/// hand are checked against the count before any indexing could run off the
/// end.
fn shm_blit_layout(
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
    pixels_len: usize,
    what: &str,
) -> Result<(usize, usize), String> {
    let row = size.w as i64 * 4;
    let want = row.checked_mul(size.h as i64);
    if size.w <= 0 || size.h <= 0 || want.is_none_or(|want| want > i32::MAX as i64) {
        return Err(format!(
            "{what} is {}x{}, which is not a size that can be copied",
            size.w, size.h
        ));
    }
    let Some(want) = want else {
        return Err(format!(
            "{what} is {}x{}, which is not a size that can be copied",
            size.w, size.h
        ));
    };
    if (pixels_len as i64) < want {
        return Err(format!(
            "the {what} frame is {pixels_len} bytes and {}x{} needs {want}",
            size.w, size.h,
        ));
    }
    Ok((want as usize, row as usize))
}

/// Where a blit may write in the client's buffer: the byte offset of the
/// first row and the row pitch, checked against the mapping's length.
///
/// `data.offset` and `data.stride` are the client's own `create_buffer`
/// arguments, both signed `i32` on the wire, and the copy writes `rows` rows
/// of `row` bytes at `stride` spacing starting at `offset` — so it reaches
/// byte `offset + (rows - 1) * stride + row` of the mapping. Everything
/// about that is validated here rather than taken on trust from Smithay's
/// `create_buffer` checks: a negative `offset` or `stride` would wrap through
/// `as usize` into a pointer far past the mapping, a `stride` tighter than
/// one row makes later rows overwrite earlier ones and the last row land
/// past a legal offset, and a large-but-legal geometry can still end beyond
/// `len` once padding is counted. All the arithmetic is checked; nothing
/// here may overflow into a passing answer.
pub(crate) fn shm_buffer_geometry(
    data_offset: i32,
    data_stride: i32,
    len: usize,
    row: usize,
    rows: usize,
) -> Result<(usize, usize), String> {
    let offset = usize::try_from(data_offset)
        .map_err(|_| format!("the client's buffer offset is {data_offset}"))?;
    let stride = usize::try_from(data_stride)
        .map_err(|_| format!("the client's buffer stride is {data_stride}"))?;
    if stride < row {
        return Err(format!(
            "the client's buffer stride is {stride} and one row of the copy is {row} bytes"
        ));
    }
    let Some(end) = rows
        .saturating_sub(1)
        .checked_mul(stride)
        .and_then(|into| offset.checked_add(into))
        .and_then(|end| end.checked_add(row))
    else {
        return Err(format!(
            "the client's buffer geometry overflows: offset {data_offset}, stride {data_stride}"
        ));
    };
    if end > len {
        return Err(format!(
            "the copy would end at byte {end} of the client's {len}-byte buffer"
        ));
    }
    Ok((offset, stride))
}

/// [`shm_buffer_geometry`] as the serve-time blit names it: the checked
/// destination for one copy of `rows` rows of `row` bytes.
///
/// Kept as its own name because the blit's refusals read as the copy's
/// refusals; the queue-time checks in `screencopy.rs` and
/// `handlers/capture.rs` call [`shm_buffer_geometry`] directly so a doomed
/// buffer fails before a full composite is spent on it.
fn shm_blit_dest(
    data_offset: i32,
    data_stride: i32,
    len: usize,
    row: usize,
    rows: usize,
) -> Result<(usize, usize), String> {
    shm_buffer_geometry(data_offset, data_stride, len, row, rows)
}

/// How much of a window sits on one screen, in square logical pixels.
///
/// The measure the serving output is picked by: the screen holding most of the
/// window is the one that composites it, so a window moved across a boundary
/// changes hands exactly once, when the majority does.
fn cast_overlap(screen: Rectangle<i32, Logical>, window: Rectangle<i32, Logical>) -> i64 {
    screen
        .intersection(window)
        .map(|overlap| overlap.size.w as i64 * overlap.size.h as i64)
        .unwrap_or(0)
}

/// The name of the output that serves a window's casts: most of the window,
/// first past the post on ties, and none when it is on no screen.
fn serving_cast_output<I, S>(outputs: I, window: Rectangle<i32, Logical>) -> Option<String>
where
    I: IntoIterator<Item = (S, Option<Rectangle<i32, Logical>>)>,
    S: AsRef<str>,
{
    let mut best: Option<(i64, String)> = None;
    for (name, screen) in outputs {
        let Some(screen) = screen else { continue };
        let area = cast_overlap(screen, window);
        if area > 0 && best.as_ref().is_none_or(|(top, _)| area > *top) {
            best = Some((area, name.as_ref().to_owned()));
        }
    }
    best.map(|(_, name)| name)
}

/// One configured widget as the shell draws it.
///
/// Written once. The `bar_widgets` additions and the `bar_items` override
/// name the same six widgets, and this mapping used to be spelled out under
/// each — twice that had to agree, on the promise that nothing else would
/// ever add a seventh kind to only one of them.
fn bar_widget_ipc(widget: &crate::config::BarWidgetConfig) -> viewport_ipc::event::BarWidget {
    match widget {
        crate::config::BarWidgetConfig::Disk { path } => {
            viewport_ipc::event::BarWidget::Disk { path: path.clone() }
        }
        crate::config::BarWidgetConfig::Weather { location } => {
            viewport_ipc::event::BarWidget::Weather {
                location: location.clone(),
            }
        }
        crate::config::BarWidgetConfig::Volume => viewport_ipc::event::BarWidget::Volume,
        crate::config::BarWidgetConfig::Mic => viewport_ipc::event::BarWidget::Mic,
        crate::config::BarWidgetConfig::Mpris => viewport_ipc::event::BarWidget::Mpris,
        crate::config::BarWidgetConfig::Battery => viewport_ipc::event::BarWidget::Battery,
        crate::config::BarWidgetConfig::Ai { provider, .. } => viewport_ipc::event::BarWidget::Ai {
            provider: provider.name().to_owned(),
        },
        crate::config::BarWidgetConfig::Custom { name, options } => {
            viewport_ipc::event::BarWidget::Custom {
                name: name.clone(),
                options: options.clone(),
            }
        }
    }
}

/// What the background samplers owe one drawn widget.
///
/// The wiring under the bar config re-matched the enum once per consumer —
/// mounts here, volume there, players further down — which was a match per
/// question and a chance each to forget a kind. One capability record
/// instead: a widget says here what it costs to draw, and every sampler
/// folds the same answer.
#[derive(Default)]
struct Sampling {
    /// Whether anything drawn reads the `status.update` sample at all: one of
    /// the shipped cpu/memory/load/disk/net modules, a disk/volume/mic widget,
    /// or a custom widget whose script the compositor cannot see into. With
    /// this false the periodic status tick samples nothing.
    status: bool,
    /// Mounts to stat. A disk widget's own; several disks, several mounts.
    mounts: Vec<String>,
    /// The default sink, over `wpctl`.
    volume: bool,
    /// The default source, over the same.
    mic: bool,
    /// Every media player on the session, for the mpris widget.
    players: bool,
    /// The battery, from the power worker.
    battery: bool,
}

/// The `bar_items` module names whose elements are filled from a status
/// sample. `mode`, `clock` and an unknown name draw nothing from it.
const STATUS_MODULES: [&str; 5] = ["cpu", "memory", "load", "disk", "net"];

/// Whether an explicit `bar_items` override draws anything the status sampler
/// fills.
///
/// With no override the shipped modules are always there, so the caller asks
/// this only when one is present. `custom` conservatively counts: its script
/// is handed the sample through its context and the compositor cannot see
/// whether it reads it.
fn bar_items_need_status(items: &[crate::config::BarItemConfig]) -> bool {
    items.iter().any(|item| match item {
        crate::config::BarItemConfig::Module(name) => STATUS_MODULES.contains(&name.as_str()),
        crate::config::BarItemConfig::Widget(widget) => widget.sampling().status,
    })
}

/// Whether a status sample taken now would reach anything that draws it.
///
/// The two ways a shell is attached: an out-of-process session's is one of the
/// control socket's clients, and a `wpe` build's is a page in this process
/// which never opens the socket. With neither, `Ipc::broadcast` has an empty
/// map to send the sample to and `ViewportState::post` has no page to hand it.
///
/// This decides only the expensive half of a sample — the `statvfs` per
/// configured mount and the `wpctl` per audio node. The `/proc` reads happen
/// on every tick either way, because they are what the next CPU and network
/// figures are rates against. See `ViewportState::status_tick_periodic`.
fn status_is_heard(socket_clients: usize, pages: usize) -> bool {
    socket_clients > 0 || pages > 0
}

impl crate::config::BarWidgetConfig {
    /// What has to be sampled for this widget to have numbers to draw.
    ///
    /// Nothing for the weather: the shell fetches that itself, which is why
    /// it is the one widget whose absence costs no worker anything.
    fn sampling(&self) -> Sampling {
        match self {
            crate::config::BarWidgetConfig::Disk { path } => Sampling {
                status: true,
                mounts: vec![path.clone().unwrap_or_else(|| "/".to_owned())],
                ..Sampling::default()
            },
            crate::config::BarWidgetConfig::Weather { .. } => Sampling::default(),
            crate::config::BarWidgetConfig::Volume => Sampling {
                status: true,
                volume: true,
                ..Sampling::default()
            },
            crate::config::BarWidgetConfig::Mic => Sampling {
                status: true,
                mic: true,
                ..Sampling::default()
            },
            // The player and battery widgets are fed by their own workers and
            // draw nothing out of a status sample.
            crate::config::BarWidgetConfig::Mpris => Sampling {
                players: true,
                ..Sampling::default()
            },
            crate::config::BarWidgetConfig::Battery => Sampling {
                battery: true,
                ..Sampling::default()
            },
            crate::config::BarWidgetConfig::Ai { .. } => Sampling::default(),
            // A user script reads `status` out of its context, but the
            // compositor has no way to see whether it does; keep the sample
            // running rather than let a widget go stale.
            crate::config::BarWidgetConfig::Custom { .. } => Sampling {
                status: true,
                ..Sampling::default()
            },
        }
    }
}

/// A transform by the name the config file uses, which is sway's.
fn parse_transform(text: &str) -> Option<Transform> {
    match text {
        "normal" | "0" => Some(Transform::Normal),
        "90" => Some(Transform::_90),
        "180" => Some(Transform::_180),
        "270" => Some(Transform::_270),
        "flipped" => Some(Transform::Flipped),
        "flipped-90" => Some(Transform::Flipped90),
        "flipped-180" => Some(Transform::Flipped180),
        "flipped-270" => Some(Transform::Flipped270),
        _ => None,
    }
}

/// A window being dragged with Mod4 and a button held.
///
/// The compositor follows the pointer and the shell does the arithmetic: where
/// a window may go, and how big it may be, are questions about the layout —
/// and the layout is the shell's.
/// What a pointer drag is doing.
///
/// Three gestures on one mechanism, because all three need the same thing: a
/// button held down, deltas while it is, and a grab that survives the pointer
/// crossing onto a client — the drag belongs to whoever started it, wherever
/// the hand goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    /// Left button on a window: move it.
    Move,
    /// Right button on a window: resize it.
    Resize,
    /// Left button on the desktop, where there is no window at all. Nothing to
    /// move, so it moves the view instead — which is only meaningful to a
    /// layout that has one, and is dropped by every layout that does not.
    Pan,
}

pub struct PointerDrag {
    /// The window being dragged. Meaningless for [`DragKind::Pan`], which is
    /// about the desktop rather than about anything on it.
    pub id: u32,
    /// The button held down, which is the one whose release ends this drag.
    ///
    /// Kept because the other one can be pressed and released in the middle of
    /// a drag without meaning anything to it, and a drag that ended on
    /// whichever button came up next let go of the window while it was still
    /// being held.
    pub button: u32,
    /// Which of the three gestures this is.
    pub kind: DragKind,
    /// For a resize, which corner it took hold of, as `(west, north)`: whether
    /// the left edge moves and whether the top one does. `(false, false)` — the
    /// bottom right, which is what every resize used to be — for the other two
    /// gestures, which move no edges at all.
    ///
    /// Settled at the press and kept for the whole drag: the pointer crossing
    /// the middle of the window mid-drag is not a change of mind about which
    /// corner is in the hand.
    pub edges: (bool, bool),
    /// Exact xdg-shell edge name for client-driven resizes. Mod4 resizes infer
    /// a corner from `edges` instead.
    pub edge: Option<&'static str>,
    /// Where the pointer was when the last delta was worked out.
    pub last: smithay::utils::Point<f64, smithay::utils::Logical>,
    /// Motion too small to be worth a whole pixel yet.
    ///
    /// Kept rather than rounded away: a slow drag is a stream of fractional
    /// deltas, and rounding each one to zero is a window that does not move at
    /// all until the pointer is thrown across the desk.
    pub pending: (f64, f64),
    /// When the shell was last told, so a mouse reporting a thousand times a
    /// second does not ask for a thousand relayouts.
    pub sent: Option<std::time::Instant>,
    /// True when xdg-shell or XWayland started the gesture from a client. Its
    /// pointer grab owns the release; Mod4 drags are ended directly by the
    /// input path instead.
    pub client_requested: bool,
}

/// Record one turn of client-request dispatch. Split out so the call site
/// above stays a single expression.
#[allow(dead_code)]
fn state_dispatches(log: &mut crate::udev::FrameLog, nanos: u64, messages: u64) {
    log.protocol_dispatches += 1;
    log.protocol_nanos += nanos;
    log.protocol_messages += messages;
}

/// A point on screen, in the coordinates of something drawn `scale` smaller
/// about `origin`.
///
/// The inverse of what `RescaleRenderElement` does in render.rs, and the whole
/// of what a hit test on a shrunken window needs: the client was never resized,
/// so the point it should be asked about is the one it would have been at if
/// the shrinking had not happened.
///
/// A free function so that the arithmetic — the part that is wrong in a way
/// nobody can see until they click — is checkable without a `Space`, an output
/// or a client.
fn unscale_about(
    origin: Point<f64, Logical>,
    pos: Point<f64, Logical>,
    scale: f64,
) -> Point<f64, Logical> {
    (
        origin.x + (pos.x - origin.x) / scale,
        origin.y + (pos.y - origin.y) / scale,
    )
        .into()
}

/// Which of the three bands a window belongs in, bottom to top.
///
/// The whole of the compositor's stacking policy: the shell owns layout, and
/// this is the one ordering rule kept away from it. `Ord` is the policy — a
/// bigger `Layer` sits in front of a smaller one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    /// Everything the shell laid out, which is the desktop as such.
    Tiled,
    /// A dialog, a palette, a picture-in-picture: deliberately put in front.
    Floating,
    /// An X11 menu or tooltip, which places itself and is no view at all.
    Override,
}

impl Layer {
    // Hashed by id: see the note on `restack`.
    #[allow(clippy::mutable_key_type)]
    fn of(
        window: &smithay::desktop::Window,
        floating: &std::collections::HashSet<smithay::desktop::Window>,
    ) -> Self {
        if window
            .x11_surface()
            .is_some_and(|x11| x11.is_override_redirect())
        {
            // Override wins over floating for a window that is somehow both,
            // which is where the two passes in `restack` would leave it too:
            // the second pass runs last, so it ends up on top.
            Layer::Override
        } else if floating.contains(window) {
            Layer::Floating
        } else {
            Layer::Tiled
        }
    }
}

/// Whether a stack, bottom to top, is already in the order `restack` wants.
///
/// Which is exactly "never goes back down a band". A stack that passes this is
/// one the raises would leave untouched — they preserve relative order within a
/// band and every band is already above the one below it — so it is safe to
/// skip them, and skipping them is what keeps a still desktop from shuffling
/// its space on every frame the shell draws.
fn is_layered(stack: &[Layer]) -> bool {
    stack.windows(2).all(|pair| pair[0] <= pair[1])
}

/// What the undrawn-window watchdog should do about one placed window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndrawnAction {
    /// Nothing yet: the frame has not had time, or a stage is still due.
    Idle,
    /// Ask for another frame.
    AskRedraw,
    /// Stop asking, and say what was seen.
    GiveUp,
}

/// How long a placed window may go without a submitted frame carrying it
/// before the watchdog acts. The later stages are multiples of it.
const UNDRAWN_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// How long a visible window may be drawn at zero opacity before the fade that
/// put it there is treated as lost.
const SEE_THROUGH_GRACE: std::time::Duration = std::time::Duration::from_millis(750);

/// What to do about a visible window drawn at zero opacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZeroOpacityAction {
    /// First sighting: start the clock and keep watching.
    Start,
    /// Inside the grace period.
    Wait,
    /// The fade has had its beat and never finished.
    Heal,
}

fn zero_opacity_action(
    since: Option<std::time::Instant>,
    now: std::time::Instant,
) -> ZeroOpacityAction {
    match since {
        None => ZeroOpacityAction::Start,
        Some(at) if now.saturating_duration_since(at) < SEE_THROUGH_GRACE => {
            ZeroOpacityAction::Wait
        }
        Some(_) => ZeroOpacityAction::Heal,
    }
}

/// The whole decision, kept out of `settle_undrawn_views` so it can be tested
/// without a compositor: given when the window was placed, when a submitted
/// frame last carried it and how many asks have already gone out, say what to
/// do now.
fn undrawn_action(
    now: std::time::Instant,
    placed: std::time::Instant,
    drawn: Option<std::time::Instant>,
    asks: u8,
) -> UndrawnAction {
    // A frame that carried this rectangle settled the debt; one that carried an
    // earlier rectangle says nothing about this one.
    if drawn.is_some_and(|drawn| drawn >= placed) {
        return UndrawnAction::Idle;
    }
    let waited = now.saturating_duration_since(placed);
    match asks {
        0 if waited >= UNDRAWN_GRACE => UndrawnAction::AskRedraw,
        1 if waited >= UNDRAWN_GRACE * 3 => UndrawnAction::AskRedraw,
        2 if waited >= UNDRAWN_GRACE * 6 => UndrawnAction::GiveUp,
        _ => UndrawnAction::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config_apply::{
        motion_category, validated_bezier, MOTION_WINDOW_STYLES, MOTION_WORKSPACE_STYLES,
    };

    /// A window that maps behind a lock screen is not abandoned.
    ///
    /// Nothing but the lock surface is drawn while the session is locked, so
    /// the rescue layout is skipped — but the deadline is one-shot, and the
    /// shell is exactly as broken after the unlock as it was before it.
    /// Taking the arming for a rescue that was never drawn leaves the window
    /// unplaced for good: nothing arms a new deadline unless another window
    /// happens to map. The arming has to survive the lock.
    #[test]
    fn a_window_that_maps_into_a_lock_is_still_owed_a_rescue() {
        use crate::handlers::test_client::Harness;

        let mut h = Harness::new("watchdog-lock");
        let (id, _surface, _xdg_surface, _toplevel, _buffer) = h.create_and_map(300, 200, "locked");
        let deadline = h
            .state
            .watchdog
            .pending()
            .expect("a window the shell has not placed is watched");
        assert!(!h.state.views.get(id).expect("view").placed);

        // The session locks with the deadline still running, and it comes due
        // behind the lock screen.
        h.state.locked = true;
        h.state.watchdog_fire(deadline);

        assert!(
            !h.state.views.get(id).expect("view").placed,
            "a rescue laid out behind a lock screen is a screen nobody can see"
        );
        let after_lock = h
            .state
            .watchdog
            .pending()
            .expect("the lock must not spend the arming: the window is still owed a rectangle");
        assert_ne!(
            after_lock, deadline,
            "the deadline that fired is spent; the lock has to leave a live one behind"
        );

        // Unlocked: the deadline left behind comes due, as it would in the loop.
        h.state.locked = false;
        h.state.watchdog_fire(after_lock);

        let view = h.state.views.get(id).expect("view");
        assert!(view.placed, "the rescue happens once the lock is gone");
        assert_eq!(
            (view.box_.width, view.box_.height),
            (1920, 1080),
            "the rescue gives it the whole output, as it would have without the lock"
        );
    }

    /// A stale deadline firing behind the lock must not re-arm over the live
    /// arming.
    ///
    /// Timers cannot be un-queued, so a superseded timer still fires. The
    /// locked branch used to re-arm unconditionally, which bumped the epoch
    /// and replaced the live deadline with a fresh full timeout: each stale
    /// fire behind the lock postponed the post-unlock rescue by another
    /// [`crate::watchdog::TIMEOUT`]. A deadline that is not the live arming
    /// has nothing to say, locked or not.
    #[test]
    fn a_stale_deadline_firing_under_lock_does_not_supersede_the_live_arming() {
        use crate::handlers::test_client::Harness;

        let mut h = Harness::new("wd-lock-stale");
        let (id, _surface, _xdg_surface, _toplevel, _buffer) = h.create_and_map(300, 200, "stale");
        let stale = h
            .state
            .watchdog
            .pending()
            .expect("a window the shell has not placed is watched");

        // A second arming supersedes the first: `stale` is now a timer that
        // will still fire, but no longer speaks for this session.
        h.state.arm_watchdog();
        let live = h
            .state
            .watchdog
            .pending()
            .expect("the replacement arming is the live one");
        assert_ne!(live, stale);

        // The stale timer comes due behind the lock screen.
        h.state.locked = true;
        h.state.watchdog_fire(stale);

        assert_eq!(
            h.state.watchdog.pending(),
            Some(live),
            "a stale fire behind the lock must leave the live arming untouched"
        );
        assert!(
            !h.state.views.get(id).expect("view").placed,
            "no rescue is drawn behind the lock screen"
        );

        // Unlocked: the live deadline comes due and rescues as usual, on its
        // original schedule rather than a pushed-back one.
        h.state.locked = false;
        h.state.watchdog_fire(live);
        assert!(
            h.state.views.get(id).expect("view").placed,
            "the rescue happens when the live deadline comes due after unlock"
        );
    }

    /// A request that names an axis is an arrangement; one that names neither
    /// is about the mode, the scale or the rotation and must leave the
    /// remembered position alone. Writing the live rectangle down on those is
    /// how a monitor placed by a rescan became the arrangement restored from
    /// then on.
    #[test]
    fn only_a_request_that_names_a_position_may_move_the_memory() {
        assert!(names_a_position(Some(0), None));
        assert!(names_a_position(None, Some(1440)));
        assert!(names_a_position(Some(2560), Some(0)));
        assert!(!names_a_position(None, None));
    }

    /// The test override can only ever shorten the documented window, never
    /// lengthen it, and the unset/invalid cases keep the real deadline.
    /// Pure parser pinned here; the env read itself is one line.
    #[test]
    fn a_test_revert_override_can_only_shorten_the_documented_window() {
        let parsed = |text: &str| {
            text.parse::<f64>()
                .ok()
                .filter(|secs| *secs > 0.0 && *secs < OUTPUT_REVERT_AFTER.as_secs_f64())
                .map(std::time::Duration::from_secs_f64)
                .unwrap_or(OUTPUT_REVERT_AFTER)
        };
        assert_eq!(parsed("0.25"), std::time::Duration::from_secs_f64(0.25));
        assert_eq!(parsed("nope"), OUTPUT_REVERT_AFTER);
        assert_eq!(parsed("0"), OUTPUT_REVERT_AFTER);
        assert_eq!(parsed("-1"), OUTPUT_REVERT_AFTER);
        assert_eq!(parsed("12"), OUTPUT_REVERT_AFTER);
        assert_eq!(parsed("999"), OUTPUT_REVERT_AFTER);
    }

    /// The see-through schedule: a fade gets its beat, then the window is paid
    /// out. Nothing heals on the first sighting and nothing waits past the
    /// grace.
    #[test]
    fn a_fade_that_never_finishes_is_paid_out() {
        let now = std::time::Instant::now();
        let fresh = now - std::time::Duration::from_millis(1);
        assert_eq!(zero_opacity_action(None, now), ZeroOpacityAction::Start);
        assert_eq!(
            zero_opacity_action(Some(fresh), now),
            ZeroOpacityAction::Wait
        );
        let old = now - std::time::Duration::from_millis(800);
        assert_eq!(zero_opacity_action(Some(old), now), ZeroOpacityAction::Heal);
    }

    fn at(x: f64, y: f64) -> Point<f64, Logical> {
        (x, y).into()
    }

    /// The watchdog's whole schedule: silence for the grace period, one ask,
    /// then a second, then a report, then nothing.
    ///
    /// This is the bound that keeps "a placed window the frames have not
    /// carried" from turning into a redraw per turn of the loop: a window that
    /// cannot be drawn costs three lines and three frames, not a busy loop.
    #[test]
    fn a_motion_leaf_is_validated_field_by_field() {
        let category = crate::config::MotionCategory {
            style: Some("popin".into()),
            duration: Some(120.0),
            ease: Some("  ".into()),
            bezier: Some([0.2, 0.9, 0.3, 1.0]),
            spring: Some(crate::config::MotionSpring {
                mass: Some(1.0),
                stiffness: Some(400.0),
                damping: Some(40.0),
            }),
            enabled: Some(true),
        };
        let converted = motion_category(
            "config.motion.windows_in",
            Some(&category),
            &MOTION_WINDOW_STYLES,
        )
        .expect("a leaf");
        assert_eq!(converted.style.as_deref(), Some("popin"));
        assert_eq!(converted.duration, Some(120.0));
        assert_eq!(converted.ease, None, "a blank curve is dropped");
        assert_eq!(converted.bezier, Some([0.2, 0.9, 0.3, 1.0]));
        assert_eq!(
            converted.spring,
            Some(viewport_ipc::event::MotionSpring {
                mass: 1.0,
                stiffness: 400.0,
                damping: 40.0,
            })
        );
        assert_eq!(converted.enabled, Some(true));
    }

    #[test]
    fn a_style_that_belongs_to_another_category_is_dropped() {
        let category = crate::config::MotionCategory {
            style: Some("popin".into()),
            ..Default::default()
        };
        let converted = motion_category(
            "config.motion.workspaces",
            Some(&category),
            &MOTION_WORKSPACE_STYLES,
        )
        .expect("a leaf");
        assert_eq!(converted.style, None, "popin is an arrival, not a switch");
    }

    #[test]
    fn a_spring_that_is_not_physical_is_dropped_rather_than_clamped() {
        let category = crate::config::MotionCategory {
            spring: Some(crate::config::MotionSpring {
                mass: Some(0.0),
                stiffness: Some(400.0),
                damping: Some(40.0),
            }),
            ..Default::default()
        };
        let converted =
            motion_category("config.motion.windows", Some(&category), &[]).expect("a leaf");
        assert_eq!(converted.spring, None);
    }

    #[test]
    fn a_curve_has_to_be_a_bezier() {
        assert_eq!(
            validated_bezier("m", Some([0.2, 1.0, 0.3, 1.0])),
            Some([0.2, 1.0, 0.3, 1.0])
        );
        assert_eq!(
            validated_bezier("m", Some([1.2, 1.0, 0.3, 1.0])),
            None,
            "x above 1"
        );
        assert_eq!(validated_bezier("m", Some([0.2, f64::NAN, 0.3, 1.0])), None);
    }

    #[test]
    fn an_undrawn_window_is_asked_for_twice_and_then_reported() {
        use std::time::{Duration, Instant};
        let placed = Instant::now();
        let at = |ms: u64| placed + Duration::from_millis(ms);

        assert_eq!(undrawn_action(at(0), placed, None, 0), UndrawnAction::Idle);
        assert_eq!(
            undrawn_action(at(249), placed, None, 0),
            UndrawnAction::Idle,
            "within the grace period nothing is asked"
        );
        assert_eq!(
            undrawn_action(at(250), placed, None, 0),
            UndrawnAction::AskRedraw
        );
        assert_eq!(
            undrawn_action(at(400), placed, None, 1),
            UndrawnAction::Idle,
            "the first ask is given time to land before the second"
        );
        assert_eq!(
            undrawn_action(at(750), placed, None, 1),
            UndrawnAction::AskRedraw
        );
        assert_eq!(
            undrawn_action(at(1499), placed, None, 2),
            UndrawnAction::Idle
        );
        assert_eq!(
            undrawn_action(at(1500), placed, None, 2),
            UndrawnAction::GiveUp
        );
        assert_eq!(
            undrawn_action(at(60_000), placed, None, 3),
            UndrawnAction::Idle,
            "and after the report it is left alone"
        );
    }

    /// Only a frame submitted *after* the placement settles the debt.
    ///
    /// The distinction matters: a window animated from one rectangle to
    /// another is placed again every frame, and the frame that carried the
    /// rectangle it came from is not the frame that carries the one it is
    /// going to.
    #[test]
    fn a_frame_after_the_placement_settles_the_debt() {
        use std::time::{Duration, Instant};
        let placed = Instant::now();
        let at = |ms: u64| placed + Duration::from_millis(ms);

        assert_eq!(
            undrawn_action(at(400), placed, Some(at(420)), 0),
            UndrawnAction::Idle
        );
        let before = placed - Duration::from_millis(100);
        assert_eq!(
            undrawn_action(at(400), placed, Some(before), 0),
            UndrawnAction::AskRedraw,
            "a frame from before the placement does not carry it"
        );
    }

    #[test]
    fn a_disabled_active_output_does_not_keep_the_new_window() {
        let mapped = vec!["HDMI-A-1".to_owned(), "DP-1".to_owned()];
        assert_eq!(
            new_view_output(Some("DP-1"), &mapped),
            "DP-1",
            "a mapped active output keeps new windows"
        );
        assert_eq!(
            new_view_output(Some("DP-2"), &mapped),
            "HDMI-A-1",
            "an active output that is no longer mapped falls back to the first one"
        );
        assert_eq!(new_view_output(None, &mapped), "HDMI-A-1");
        assert_eq!(new_view_output(Some("DP-2"), &[]), "");
    }

    #[test]
    fn a_bar_override_with_no_status_widget_skips_the_sampler() {
        use crate::config::{BarItemConfig, BarWidgetConfig};

        assert!(
            !bar_items_need_status(&[]),
            "an empty override draws nothing"
        );
        assert!(!bar_items_need_status(&[BarItemConfig::Module(
            "clock".to_owned()
        )]));
        assert!(bar_items_need_status(&[BarItemConfig::Module(
            "cpu".to_owned()
        )]));
        assert!(bar_items_need_status(&[BarItemConfig::Widget(
            BarWidgetConfig::Volume
        )]));
        // A custom script is handed the status sample and may read anything
        // out of it, so it counts even though the compositor cannot tell.
        assert!(bar_items_need_status(&[BarItemConfig::Widget(
            BarWidgetConfig::Custom {
                name: "graph".to_owned(),
                options: None,
            }
        )]));
        // A player is fed by its own worker, not by a status sample.
        assert!(!bar_items_need_status(&[BarItemConfig::Widget(
            BarWidgetConfig::Mpris
        )]));
    }

    /// A sample with nothing attached would be broadcast to an empty map and
    /// posted to no page, so the tick must not pay for its slow half: a
    /// `statvfs` per configured mount and two `wpctl` processes every two
    /// seconds, forever, for nobody.
    #[test]
    fn a_status_sample_is_only_heard_with_a_shell_attached() {
        assert!(!status_is_heard(0, 0), "nothing is attached");
        assert!(status_is_heard(1, 0), "an out-of-process shell's socket");
        assert!(status_is_heard(0, 1), "an in-process page");
        assert!(status_is_heard(3, 2), "both");
    }

    /// A stand-in for whatever a renderer composites into, which is a DMA-BUF
    /// under Vulkan and a renderbuffer under GLES. Only its identity matters
    /// here: the question is whether the same buffer comes back.
    #[derive(Debug, PartialEq, Eq)]
    struct Target(u32);

    fn shape(
        w: i32,
        h: i32,
    ) -> (
        smithay::backend::allocator::Fourcc,
        smithay::utils::Size<i32, smithay::utils::Buffer>,
    ) {
        (smithay::backend::allocator::Fourcc::Xrgb8888, (w, h).into())
    }

    /// The whole point of holding them: a share that reads its frames back
    /// composites into a buffer of a screen's size thirty times a second, and
    /// allocating one per frame is fifteen megabytes of VRAM churned per frame
    /// for a buffer whose shape never changes.
    #[test]
    fn a_capture_of_the_same_shape_gets_the_same_buffer_back() {
        let mut held: Vec<Box<dyn std::any::Any>> = Vec::new();
        let (format, size) = shape(1920, 1080);

        assert!(
            take_scratch::<Target>(&mut held, format, size).is_none(),
            "nothing is held before the first capture"
        );
        keep_scratch(&mut held, format, size, Target(1));

        assert_eq!(
            take_scratch::<Target>(&mut held, format, size),
            Some(Target(1)),
            "the second capture draws into the first one's buffer"
        );
        assert!(
            held.is_empty(),
            "and it is out of the pool while it is being drawn into"
        );
    }

    /// A buffer of the wrong size is not a buffer: the capture would be
    /// composited into something that cannot hold it. A resized source
    /// allocates, which is what the pool is for the frame after.
    #[test]
    fn a_capture_of_another_shape_does_not_take_one_that_will_not_fit() {
        let mut held: Vec<Box<dyn std::any::Any>> = Vec::new();
        let (format, size) = shape(1920, 1080);
        keep_scratch(&mut held, format, size, Target(1));

        let (_, other) = shape(1280, 720);
        assert!(take_scratch::<Target>(&mut held, format, other).is_none());
        assert_eq!(held.len(), 1, "and the one that is held stays held");
    }

    /// Held between frames is not held for ever. A desk whose windows are
    /// resized while a share follows them would otherwise keep a screen's
    /// worth of memory for every size it ever passed through.
    #[test]
    fn the_pool_does_not_grow_past_what_is_being_captured() {
        let mut held: Vec<Box<dyn std::any::Any>> = Vec::new();
        for n in 0..(KEPT_CAPTURE_TARGETS as u32 + 3) {
            let (format, size) = shape(100 + n as i32, 100);
            keep_scratch(&mut held, format, size, Target(n));
        }
        assert_eq!(held.len(), KEPT_CAPTURE_TARGETS);

        // The oldest went, so the first shape has to be allocated again.
        let (format, first) = shape(100, 100);
        assert!(take_scratch::<Target>(&mut held, format, first).is_none());
        // And the newest is still there.
        let (format, last) = shape(100 + KEPT_CAPTURE_TARGETS as i32 + 2, 100);
        assert!(take_scratch::<Target>(&mut held, format, last).is_some());
    }

    /// The stacking policy itself, which is what `Ord` on `Layer` is.
    ///
    /// A float behind a tiled window is not merely hard to see but unreachable,
    /// because the space is what a click is tested against as well as what the
    /// renderer draws from; an X11 menu behind a float is the same fault one
    /// layer up.
    #[test]
    fn a_float_is_in_front_of_the_layout_and_a_menu_in_front_of_both() {
        assert!(Layer::Floating > Layer::Tiled);
        assert!(Layer::Override > Layer::Floating);
    }

    /// What `restack` skips on, so it had better be exactly the stacks the
    /// raises would have left alone.
    #[test]
    fn a_stack_that_never_goes_back_down_is_already_right() {
        assert!(is_layered(&[]));
        assert!(is_layered(&[Layer::Floating]));
        assert!(is_layered(&[Layer::Tiled, Layer::Tiled, Layer::Floating]));
        assert!(is_layered(&[
            Layer::Tiled,
            Layer::Floating,
            Layer::Floating,
            Layer::Override
        ]));
    }

    /// And the ones it must not skip. Each of these is a window that has to
    /// move, and a `restack` that returned early on one of them is the bug this
    /// whole function exists to prevent.
    #[test]
    fn a_stack_that_drops_back_down_has_to_be_restacked() {
        // The float that a newly mapped tiled window landed on top of, which
        // is what `view.layout` does on every frame of an animation.
        assert!(!is_layered(&[Layer::Floating, Layer::Tiled]));
        // A float raised over an open dropdown.
        assert!(!is_layered(&[Layer::Override, Layer::Floating]));
        // And one buried in the middle of a stack that is otherwise fine.
        assert!(!is_layered(&[
            Layer::Tiled,
            Layer::Floating,
            Layer::Tiled,
            Layer::Floating
        ]));
    }

    /// The corner a window is scaled about does not move, whatever the scale.
    /// Everything else is measured from it.
    #[test]
    fn the_corner_is_where_the_scaling_happens() {
        let origin = at(100.0, 50.0);
        for scale in [0.25, 0.5, 1.0] {
            assert_eq!(unscale_about(origin, origin, scale), origin, "at {scale}");
        }
    }

    /// Half size: a point twenty pixels from the corner on screen is forty
    /// pixels into the client, because the client was never made smaller — it
    /// is drawn smaller.
    #[test]
    fn a_point_on_a_shrunken_window_is_further_into_the_client() {
        let origin = at(100.0, 50.0);
        let hit = unscale_about(origin, at(120.0, 70.0), 0.5);
        assert_eq!(hit, at(140.0, 90.0));

        // And the error grows with the distance, which is why this shows up as
        // "the left of the window works and the right of it does not" rather
        // than as a constant offset anybody would spot at once.
        let near = unscale_about(origin, at(102.0, 52.0), 0.5);
        let far = unscale_about(origin, at(500.0, 450.0), 0.5);
        assert_eq!(near, at(104.0, 54.0));
        assert_eq!(far, at(900.0, 850.0));
    }

    /// Full size changes nothing at all — every window in every layout that
    /// does not shrink one.
    #[test]
    fn an_unscaled_window_is_left_alone() {
        let origin = at(100.0, 50.0);
        for point in [at(0.0, 0.0), at(100.0, 50.0), at(1920.0, 1080.0)] {
            assert_eq!(unscale_about(origin, point, 1.0), point);
        }
    }

    fn screen(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The measure the serving output is picked by, and the thing a straddling
    /// window's share depends on: most of the window wins, so a share drawn on
    /// one screen is skipped on the other instead of composited twice.
    #[test]
    fn a_straddling_window_is_served_by_the_screen_holding_most_of_it() {
        let left = screen(0, 0, 1920, 1080);
        let right = screen(1920, 0, 1920, 1080);
        // Two thirds of it on the left.
        let window = screen(1000, 100, 1800, 800);
        let names = [("left", Some(left)), ("right", Some(right))];
        assert_eq!(serving_cast_output(names, window), Some("left".to_owned()));

        // And when it moves over the boundary far enough, it changes hands —
        // once, which is the whole point of picking one.
        let moved = screen(1500, 100, 1800, 800);
        assert_eq!(serving_cast_output(names, moved), Some("right".to_owned()));
    }

    /// A tie has to go somewhere deterministic, or a window sitting exactly
    /// across two equal halves would change hands frame by frame. First past
    /// the post: the space's order decides, and that order is stable for as
    /// long as the set of monitors is.
    #[test]
    fn an_even_straddle_serves_the_first_screen() {
        let left = screen(0, 0, 1000, 500);
        let right = screen(1000, 0, 1000, 500);
        let window = screen(750, 0, 500, 400); // half on each
        let names = [("left", Some(left)), ("right", Some(right))];
        assert_eq!(serving_cast_output(names, window), Some("left".to_owned()));
        // First past the post, so the same tie in the other order goes the
        // other way — which is still one answer per window per period.
        let swapped = [("right", Some(right)), ("left", Some(left))];
        assert_eq!(
            serving_cast_output(swapped, window),
            Some("right".to_owned())
        );
    }

    /// A window on no screen serves from nowhere, and one that only touches a
    /// screen's edge overlaps nothing and is not served from there either.
    #[test]
    fn a_window_on_no_screen_is_served_by_nothing() {
        let left = screen(0, 0, 1920, 1080);
        let names = [("left", Some(left))];
        // Off every screen entirely.
        assert_eq!(
            serving_cast_output(names, screen(5000, 5000, 100, 100)),
            None
        );
        // Touching the edge is not being on it: zero area, no service.
        assert_eq!(
            serving_cast_output(names, screen(1920, 100, 200, 200)),
            None
        );
        // A screen with no geometry yet (mid-arrival) is simply not a candidate.
        let absent = [("left", None::<Rectangle<i32, Logical>>)];
        assert_eq!(serving_cast_output(absent, screen(10, 10, 50, 50)), None);
    }

    fn size(w: i32, h: i32) -> smithay::utils::Size<i32, Physical> {
        smithay::utils::Size::from((w, h))
    }

    /// The byte counts a shared-memory copy needs, at an ordinary size.
    #[test]
    fn a_blit_of_a_real_frame_names_its_bytes() {
        let (want, row) = shm_blit_layout(size(1920, 1080), 1920 * 1080 * 4, "the copy")
            .expect("a normal frame fits");
        assert_eq!((want, row), (1920 * 1080 * 4, 1920 * 4));
    }

    /// A client message can name any size at all. One that does not fit an
    /// i32 in `w * h * 4` used to wrap in release and panic in debug; either
    /// way it must be refused before anything indexes or allocates.
    #[test]
    fn an_absurd_size_is_refused_rather_than_overflowed() {
        // The largest product there is, which overflowed the old i32 math.
        assert!(shm_blit_layout(size(i32::MAX, i32::MAX), usize::MAX, "the copy").is_err());
        // Fits an i64 but not what this compositor will blit.
        assert!(shm_blit_layout(size(1 << 20, 1 << 20), usize::MAX, "the window").is_err());
        // Empty is not a size. A negative one cannot even be built — Smithay's
        // `Size` refuses it at the constructor, which is its own door.
        assert!(shm_blit_layout(size(0, 100), usize::MAX, "the copy").is_err());
    }

    /// The pixels on hand are counted against what the size asks for, so the
    /// row-by-row indexing below cannot run off the end of the frame.
    #[test]
    fn a_blit_without_enough_pixels_is_refused() {
        assert!(shm_blit_layout(size(1920, 1080), 100, "the copy").is_err());
        // Exactly enough passes, a byte short does not.
        assert!(shm_blit_layout(size(4, 2), 32, "the copy").is_ok());
        assert!(shm_blit_layout(size(4, 2), 31, "the copy").is_err());
    }

    /// The destination side of the same check: the writes land at the
    /// client's offset and stride, not at the packed ones the pixels use, and
    /// the geometry the client asked for has to fit its own mapping.
    #[test]
    fn a_blit_lands_inside_the_clients_buffer() {
        // Packed rows, exactly the mapping's length.
        assert_eq!(shm_blit_dest(0, 16, 32, 16, 2), Ok((0, 16)));
        // Padding in the stride and a non-zero offset, the far edge of the
        // last row still inside.
        assert_eq!(shm_blit_dest(8, 32, 72, 16, 2), Ok((8, 32)));
        // One byte short of the last row's end is refused.
        assert!(shm_blit_dest(8, 32, 55, 16, 2).is_err());
    }

    /// And the geometry a hostile client can name: signed arguments that
    /// would wrap, a stride tighter than one row, and products that overflow.
    #[test]
    fn a_hostile_buffer_geometry_is_refused() {
        assert!(shm_blit_dest(-1, 16, 1 << 20, 16, 2).is_err());
        assert!(shm_blit_dest(0, -16, 1 << 20, 16, 2).is_err());
        assert!(shm_blit_dest(0, -1, 1 << 20, 16, 2).is_err());
        // A stride that cannot hold one full row would drop the last rows
        // past a legal offset even where Smithay's own checks pass.
        assert!(shm_blit_dest(0, 8, 1 << 20, 16, 2).is_err());
        // The largest signed values cannot overflow `usize`, but a mapping
        // that claims to hold them is refused all the same.
        assert!(shm_blit_dest(i32::MAX, i32::MAX, 1 << 20, 16, 2).is_err());
    }

    /// The queue-time checks in `screencopy.rs` and `handlers/capture.rs`
    /// call the same far-edge computation the blit does, as
    /// `shm_buffer_geometry`: a buffer declared at the frame's size in a
    /// pool one row short, or shifted a row into a pool the frame's
    /// packing overflows, is refused there — before a composite is spent
    /// on it — rather than only at serve time. (Smithay's `create_buffer`
    /// rejects most of these shapes first with a protocol error; what
    /// reaches the queue check is a buffer sized to stale constraints,
    /// which is the `ext-image-copy-capture` case. The computation is
    /// pinned here either way, so the two call sites cannot drift apart.)
    #[test]
    fn the_queue_time_geometry_check_refuses_a_short_mapping() {
        // 16x2 at 4 bytes a pixel: row 16, stride 16, pool one row short.
        assert!(shm_buffer_geometry(0, 16, 16, 16, 2).is_err());
        // Shifted a row in: the last row ends a row past the pool.
        assert!(shm_buffer_geometry(16, 16, 32, 16, 2).is_err());
        // Exactly the frame in exactly the pool still fits.
        assert_eq!(shm_buffer_geometry(0, 16, 32, 16, 2), Ok((0, 16)));
    }

    /// Screenshot files are created fail-if-exists, so their names have to
    /// be unique as they are made — two asked for back to back used to share
    /// a millisecond and one lost. The name and the directory it lands in
    /// live in `crate::screenshot` now, which also vets the directory leaf
    /// before trusting it.
    #[test]
    fn two_screenshots_in_a_row_name_two_files() {
        let first = crate::screenshot::screenshot_temp_path().expect("first screenshot path");
        let second = crate::screenshot::screenshot_temp_path().expect("second screenshot path");
        assert_ne!(first, second);
        // Both live under the private sweep directory, not bare /tmp.
        for path in [&first, &second] {
            assert!(path.starts_with(
                std::env::var_os("XDG_RUNTIME_DIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join("viewport-screenshots")
            ));
        }
    }

    /// What `surface_under` hands back is not the surface's origin — it is
    /// whatever makes the pointer's own subtraction come out right.
    ///
    /// The pointer computes `pointer_position - returned` and gives the client
    /// the result. The pointer position is in screen coordinates and the client
    /// thinks in its own, so returning the surface's actual origin is a window
    /// that is *found* correctly and then told a coordinate off by the whole
    /// scale error — zero at its corner and growing across it. This pins the
    /// relationship rather than the value, which is the thing that has to hold.
    #[test]
    fn the_pointer_is_handed_the_clients_own_coordinate() {
        let origin = at(200.0, 100.0);
        // Where the surface starts, and where the found subsurface sits inside
        // it. Both in the window's own coordinates, as Smithay reports them.
        let render_location = at(180.0, 80.0);
        let inner = at(12.0, 8.0);

        for scale in [1.0, 0.5, 0.25] {
            // A point on the screen, and the same point in the window's own
            // coordinates.
            let pos = at(640.0, 400.0);
            let unscaled = unscale_about(origin, pos, scale);

            // What the compositor returns, and what the pointer then works out.
            let local = at(
                unscaled.x - render_location.x - inner.x,
                unscaled.y - render_location.y - inner.y,
            );
            let returned = at(pos.x - local.x, pos.y - local.y);
            let told = at(pos.x - returned.x, pos.y - returned.y);

            assert!(
                (told.x - local.x).abs() < 1e-9 && (told.y - local.y).abs() < 1e-9,
                "at {scale}: the client is told {told:?}, not {local:?}"
            );

            // And at full size it is the plain sum it has always been, so
            // nothing changes for the layouts that never scale a window.
            if scale == 1.0 {
                assert_eq!(
                    returned,
                    at(render_location.x + inner.x, render_location.y + inner.y)
                );
            }
        }
    }

    /// Scaling out and back is where it started, which is what makes the
    /// pointer land on the pixel it is over: the renderer takes the client's
    /// point to the screen and this takes the screen's point back.
    #[test]
    fn it_is_the_inverse_of_what_the_renderer_did() {
        let origin = at(30.0, 70.0);
        for scale in [0.25, 0.4, 0.5, 0.75] {
            let client = at(640.0, 360.0);
            // What render.rs draws it at: origin + (client - origin) * scale.
            let drawn = at(
                origin.x + (client.x - origin.x) * scale,
                origin.y + (client.y - origin.y) * scale,
            );
            let back = unscale_about(origin, drawn, scale);
            assert!(
                (back.x - client.x).abs() < 1e-9 && (back.y - client.y).abs() < 1e-9,
                "at {scale}: {back:?} is not {client:?}"
            );
        }
    }

    /// A shell restart zeroes the frame count and clears the pacing ring, and
    /// the rate is a difference against a mark taken a tick earlier. Leaving
    /// the mark holding the old page's total makes the first window after the
    /// restart a subtraction from a number that no longer exists, reported
    /// beside the new ring's `count` — `shell: 0.0 frames/s (0 in 1.00s) …
    /// count=47` — which is exactly the pairing `docs/benchmarks.md` says the
    /// line carries. Every reset of the count has to reset the mark with it.
    ///
    /// Both resets live behind a shell process that a unit test cannot spawn,
    /// so the invariant is checked against the source, as
    /// `every_udev_lock_walk_keeps_the_live_ones` checks its walk.
    #[test]
    fn every_shell_frame_reset_also_resets_the_rate_mark() {
        for (file, source) in [
            (
                "state/shell_lifecycle.rs",
                include_str!("state/shell_lifecycle.rs"),
            ),
            ("shell_client.rs", include_str!("shell_client.rs")),
        ] {
            let source = source.split("#[cfg(test)]").next().unwrap_or(source);
            let reset = "self.shell_frames = 0;";
            let mut at = 0;
            let mut sites = 0;
            while let Some(offset) = source[at..].find(reset) {
                let found = at + offset;
                sites += 1;
                // The resets are one run at the top of the same branch, so
                // the mark has to be cleared in that run — before the
                // enclosing function ends and the next tick can read it.
                let after = &source[found + reset.len()..];
                let end = after.find("\n    }\n").unwrap_or(after.len());
                assert!(
                    after[..end].contains("self.shell_rate_mark = None;"),
                    "{file}: the shell_frames reset at byte {found} leaves \
                     shell_rate_mark holding the old page's count"
                );
                at = found + reset.len();
            }
            assert!(
                sites > 0,
                "{file}: no shell_frames reset found; has the reset moved?"
            );
        }
    }

    /// An unconfirmed mirror change has to be undoable. `heads()` never
    /// names a sink, so arming the revert snapshots the topology beside the
    /// heads, and the tick puts it back through `configure_mirror` — tested
    /// end to end on a headless pair: mirror the sink, arm, detach, let the
    /// deadline run, and the sink is behind its source again.
    #[test]
    fn an_unconfirmed_mirror_change_is_undone_by_the_revert() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let source = crate::headless::add(&mut state).expect("source output");
        let sink = crate::headless::add(&mut state).expect("sink output");
        let sink_output = state.any_output_by_name(&sink).expect("sink output");

        // The change going unconfirmed: the sink starts out an ordinary
        // head, the panel mirrors it, nobody confirms, the twelve seconds
        // run out.
        state.arm_output_revert();
        assert_eq!(
            state.output_revert_mirrors,
            Some(std::collections::HashMap::new()),
            "arming snapshots the topology (no mirrors yet) beside the heads"
        );
        state
            .configure_mirror(&sink_output, Some(&source))
            .expect("two identical virtual heads mirror");
        assert_eq!(state.output_mirrors.get(&sink), Some(&source));
        assert!(state.space.output_geometry(&sink_output).is_none());

        state.output_revert_tick();

        assert!(
            state.output_mirrors.is_empty(),
            "the snapshot had no sink, so the tick detaches the unconfirmed mirror"
        );
        assert!(
            state.space.output_geometry(&sink_output).is_some(),
            "detaching maps the sink back as an ordinary head"
        );
        assert!(state.output_revert.is_none() && state.output_revert_mirrors.is_none());

        // And the other direction: mirrored when armed, detached while
        // unconfirmed, mirrored again when the deadline runs.
        state
            .configure_mirror(&sink_output, Some(&source))
            .expect("mirror again for the second half");
        state.arm_output_revert();
        state
            .configure_mirror(&sink_output, None)
            .expect("detach while unconfirmed");
        assert!(state.output_mirrors.is_empty());
        state.output_revert_tick();
        assert_eq!(
            state.output_mirrors.get(&sink),
            Some(&source),
            "a sink that was mirroring when the revert was armed goes back behind its source"
        );
        assert!(state.space.output_geometry(&sink_output).is_none());
    }

    /// A head that is not in `Space` (disabled, or a sink whose source is
    /// dark) is sized by the fallback in `output_infos`. That fallback has
    /// to ceiling, as `logical_size` and `Space::output_geometry` do: at
    /// 1.75, 1920 physical pixels are 1097.14… logical and the layout is
    /// given 1098, so a rounded 1097 reported a head 1px smaller than the
    /// rectangle it would be placed at.
    #[test]
    fn a_disabled_heads_reported_size_matches_the_layouts_ceiling() {
        use smithay::output::{Mode, Scale};

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("a virtual head");
        let output = state.any_output_by_name(&name).expect("the head");
        output.change_current_state(
            Some(Mode {
                size: (1920, 1080).into(),
                refresh: 60_000,
            }),
            Some(smithay::utils::Transform::Normal),
            Some(Scale::Fractional(1.75)),
            None,
        );
        // Off: unmapped, so the size comes from the fallback.
        state.set_output_enabled(&output, false);
        assert!(state.space.output_geometry(&output).is_none());

        let info = state
            .output_infos(None)
            .into_iter()
            .find(|info| info.name == name)
            .expect("the disabled head is still reported");
        assert_eq!(
            (info.width, info.height),
            (1098, 618),
            "the fallback must ceiling like Space does (1920/1.75 \
             rounds to 1097, ceilings to 1098)"
        );
    }

    /// The remembered layout is validated whole before any head is replayed:
    /// one stale entry (an unchecked coordinate or scale from settings) used
    /// to leave the desk half-restored while its siblings moved. The check
    /// refuses the whole restore, drops the rejected entries, and leaves
    /// every head where it was.
    #[test]
    fn a_bad_remembered_entry_blocks_the_whole_restore_until_dropped() {
        use crate::output_management::MAX_LAYOUT_COORD;

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let first = crate::headless::add(&mut state).expect("first head");
        let second = crate::headless::add(&mut state).expect("second head");
        let second_output = state.any_output_by_name(&second).expect("second head");
        assert_eq!(
            state.space.output_geometry(&second_output).map(|g| g.loc.x),
            Some(1920),
            "the second virtual head lands to the right of the first"
        );

        // The first head's remembered entry is stale (past the bound); the
        // second's would move it. Neither may move.
        state.output_memory.insert(
            first.clone(),
            RememberedOutput {
                x: MAX_LAYOUT_COORD - 100,
                y: 0,
                transform: smithay::utils::Transform::Normal,
                scale: 1.0,
                mode: None,
            },
        );
        state.output_memory.insert(
            second.clone(),
            RememberedOutput {
                x: 0,
                y: 0,
                transform: smithay::utils::Transform::Normal,
                scale: 1.0,
                mode: None,
            },
        );

        state.restore_output_layout();

        assert_eq!(
            state.space.output_geometry(&second_output).map(|g| g.loc.x),
            Some(1920),
            "a rejected remembered layout moves nothing, not even the sound heads"
        );
        assert!(
            !state.output_memory.contains_key(&first),
            "the rejected entry is dropped, so the next restore is not \
             held hostage by a stale coordinate"
        );
        assert!(
            state.output_memory.contains_key(&second),
            "the sound entry is kept for the next restore"
        );

        // And with the bad entry gone the sound one replays.
        state.restore_output_layout();
        assert_eq!(
            state.space.output_geometry(&second_output).map(|g| g.loc.x),
            Some(0),
            "once the bad entry is dropped the sound head restores"
        );
    }
}
