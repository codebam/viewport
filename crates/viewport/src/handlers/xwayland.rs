// SPDX-License-Identifier: GPL-3.0-or-later
//
// X11 applications, through Xwayland. Ports src/xwayland.c.
//
// An X11 window reaches the shell as an ordinary view: same `view.added`, same
// `view.layout` back, same rectangle. That is the whole point — the shell
// draws a frame around a DOM hole and does not need to know which protocol the
// thing inside it speaks.
//
// Nothing here scales, and that is not an omission. Every rectangle in this
// file is a logical one, the same coordinate space the shell speaks; when
// `xwayland.scale` is set, the X server's own pixels are a fraction of a
// logical pixel and the conversion happens on the way through smithay's
// window manager, in both directions — a geometry read off an X window is
// divided by the scale before it reaches `configure_request` here, and a
// rectangle handed to `X11Surface::configure` is multiplied on the way out.
// Doing the arithmetic again here would square it. See
// `ViewportState::start_xwayland` for the two halves of the setting and
// `docs/protocols.md` for what it costs.
//
// Where X11 differs is who decides. An X client tells the server where it
// wants to be and expects that to happen, so `configure_request` has to be
// answered rather than ignored; the answer is the rectangle the shell gave it,
// which may not be what was asked for. Override-redirect windows — menus,
// tooltips, drag icons — are the exception: they place themselves, are never
// announced, and are drawn where they say.

use smithay::desktop::Window;
use smithay::input::pointer::Focus;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Rectangle, SERIAL_COUNTER};
use smithay::wayland::seat::WaylandFocus as _;
use smithay::wayland::selection::SelectionTarget;
use smithay::xwayland::xwm::{Reorder, ResizeEdge, WmWindowProperty, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XwmHandler};

use crate::state::ViewportState;

/// The largest edge an unplaced X11 client may ask to be configured to.
///
/// A configure request carries `u32`; a client that sends a value above
/// `i32::MAX` is not asking for a large window — the cast to the compositor's
/// signed logical geometry would wrap it negative, and a negative size flows
/// into layout and render as no sensible rectangle at all. 32768 is far past
/// any real output.
const MAX_X11_CONFIGURE_DIMENSION: u32 = 32768;

/// Last-known `_NET_WM_STATE` flags tracked for an X11 window so
/// `WmWindowProperty::NetWmState` notifications only trigger `answer_x11_*`
/// handlers on real transitions rather than unrelated atom changes such as
/// `_NET_WM_STATE_DEMANDS_ATTENTION`.
///
/// Note: compositor-initiated updates in `apply/view.rs` write directly to
/// `X11Surface` without updating this cache, so `property_notify` refreshes
/// the previous fullscreen/maximized flags from
/// `ForeignToplevelState`'s getters (and `view.minimized` for `hidden`) when a
/// view exists, falling back to this cache only for pre-view windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NetWmStateFlags {
    fullscreen: bool,
    maximized: bool,
    hidden: bool,
}

impl NetWmStateFlags {
    const FULLSCREEN: u8 = 1 << 0;
    const MAXIMIZED: u8 = 1 << 1;
    const HIDDEN: u8 = 1 << 2;

    fn from_window(window: &X11Surface) -> Self {
        Self {
            fullscreen: window.is_fullscreen(),
            maximized: window.is_maximized(),
            hidden: window.is_hidden(),
        }
    }

    fn bits(self) -> u8 {
        (u8::from(self.fullscreen) * Self::FULLSCREEN)
            | (u8::from(self.maximized) * Self::MAXIMIZED)
            | (u8::from(self.hidden) * Self::HIDDEN)
    }

    fn from_bits(bits: u8) -> Self {
        Self {
            fullscreen: bits & Self::FULLSCREEN != 0,
            maximized: bits & Self::MAXIMIZED != 0,
            hidden: bits & Self::HIDDEN != 0,
        }
    }
}

#[derive(Debug, Default)]
struct NetWmStateCache(std::sync::atomic::AtomicU8);

impl NetWmStateCache {
    fn get(&self) -> NetWmStateFlags {
        NetWmStateFlags::from_bits(self.0.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn set(&self, flags: NetWmStateFlags) {
        self.0
            .store(flags.bits(), std::sync::atomic::Ordering::Relaxed);
    }

    fn update(&self, f: impl FnOnce(&mut NetWmStateFlags)) {
        let mut flags = self.get();
        f(&mut flags);
        self.set(flags);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NetWmStateDiff {
    fullscreen: Option<bool>,
    maximized: Option<bool>,
    hidden: Option<bool>,
}

fn diff_net_wm_state(prev: NetWmStateFlags, next: NetWmStateFlags) -> NetWmStateDiff {
    NetWmStateDiff {
        fullscreen: (prev.fullscreen != next.fullscreen).then_some(next.fullscreen),
        maximized: (prev.maximized != next.maximized).then_some(next.maximized),
        hidden: (prev.hidden != next.hidden).then_some(next.hidden),
    }
}

/// Refresh the cached "before" flags with the shell's current fullscreen and
/// maximized state.
///
/// Shell-initiated transitions (`apply/view.rs::set_view_fullscreen` /
/// `set_view_maximized`) write the X11 surface and update
/// `ForeignToplevelState` but never touch `NetWmStateCache`. Without this,
/// the next client `_NET_WM_STATE` notification diffs against a stale cache:
/// a client leaving a shell-granted fullscreen looks unchanged and is
/// suppressed, while an unrelated atom write looks like a spurious grant.
fn refresh_net_wm_state_flags(
    mut prev: NetWmStateFlags,
    fullscreen: Option<bool>,
    maximized: Option<bool>,
) -> NetWmStateFlags {
    if let Some(fullscreen) = fullscreen {
        prev.fullscreen = fullscreen;
    }
    if let Some(maximized) = maximized {
        prev.maximized = maximized;
    }
    prev
}

fn net_wm_state_cache(window: &X11Surface) -> &NetWmStateCache {
    window
        .user_data()
        .insert_if_missing_threadsafe(NetWmStateCache::default);
    window
        .user_data()
        .get::<NetWmStateCache>()
        .expect("inserted above")
}

/// The xwayland-shell protocol, which is how Xwayland tells the compositor
/// that a wl_surface belongs to a given X window. Nothing to decide here but
/// the one callback below; the state is the rest of it.
impl smithay::wayland::xwayland_shell::XWaylandShellHandler for ViewportState {
    fn xwayland_shell_state(
        &mut self,
    ) -> &mut smithay::wayland::xwayland_shell::XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    /// An X window and the surface it paints into have been paired.
    ///
    /// A moment a window can be announced at, and for one that painted before
    /// the pairing the only one there will ever be: the pairing is Xwayland's
    /// word on the Wayland connection while the window itself is its word on
    /// the X11 connection, so the two are not ordered against each other, and
    /// a client that maps and paints in one go — SDL does, and Steam's
    /// self-updater is an SDL window — can have its only buffer committed
    /// before the window is known. See `announce_if_newly_mapped` for what the
    /// commit then misses and why nothing is lost by asking again here.
    fn surface_associated(&mut self, _xwm: XwmId, wl_surface: WlSurface, _window: X11Surface) {
        self.announce_if_newly_mapped(&wl_surface);
    }
}

impl XwmHandler for ViewportState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        // Smithay takes the window manager from here as the first act of
        // every X11 dispatch, and the type leaves no way to decline one: this
        // must return a live `X11Wm`, and one cannot be made except by
        // `X11Wm::start_wm` over Xwayland's socket — so `None` cannot be
        // answered with a no-op even if it could arrive. What keeps it from
        // arriving is upstream of here: `X11Wm::start_wm` registers the only
        // event source these calls come from and returns the `X11Wm`, which
        // the XWayland `Ready` handler stores in `self.xwm` in the same
        // event-loop turn (a source inserted mid-turn is first dispatched on
        // the next one), and nothing ever clears the field afterwards — every
        // dispatch is served by the very window manager whose source is
        // delivering it. Every other reader of `self.xwm` — the clipboard
        // paths in `handlers/mod.rs` and `clipboard_launcher.rs` — treats
        // `None` as a no-op, and `xwm` is the only accessor that cannot.
        self.xwm.as_mut().expect("the window manager is running")
    }

    /// The X server is gone: its selections are gone with it.
    ///
    /// Smithay reports a dead connection here and on no other path (the
    /// XWayland `Error` event is startup-only), so this is the one place the
    /// seat's X-owned offers can be cleared — left standing, they advertise
    /// mime types nobody can answer and swallow pastes into a dead
    /// connection, EOF for the rest of the session or until something else
    /// is copied. Both selections the X side could hold are cleared, but
    /// only where the X side still owns them (`x11_may_retract`): clearing
    /// a History offer the user picked just before the crash would take
    /// away a clipboard the bridge's death has nothing to do with. The
    /// recorded offer for a cleared selection goes too, for the same reason
    /// `cleared_selection` records `None`: a restarted Xwayland must not be
    /// told, through `announce_selection_to_xwayland`, about offers whose
    /// owner is gone — and a History offer still standing keeps its record
    /// for the same reason. When the clipboard offer is the one cleared,
    /// its paste mark ends with it (`offer_ended`); a standing History
    /// offer keeps its mark. There is nobody to announce to here, so unlike
    /// `retract_clipboard`'s retraction this does not call
    /// `new_selection(None)` on the dying bridge — clearing the seat and
    /// the record is the whole withdrawal.
    ///
    /// The dead window manager and display number go with them:
    /// `self.xwm` would otherwise keep answering `Some` for calls that can
    /// only fail, and `child_display_env` would keep handing children a
    /// DISPLAY that points at nothing. A restarted Xwayland re-announces
    /// through `announce_selection_to_xwayland` as usual, and clips nothing
    /// it cannot serve.
    ///
    /// The windows go too, and they were the half that stayed visible: a
    /// managed X11 view in the registry and an override-redirect element
    /// in the `Space` are both this server's, and neither unmaps itself
    /// when the connection dies — every X client is gone, so no unmap or
    /// destroy will ever arrive for them. Left standing they were drawn
    /// for the rest of the session, holding keyboard focus and pointer
    /// capture over a connection that no longer exists, and a restarted
    /// Xwayland inherited a desk full of its predecessor's windows.
    fn disconnected(&mut self, _xwm: XwmId) {
        use smithay::wayland::selection::data_device::{
            clear_data_device_selection, current_data_device_selection_userdata,
        };
        use smithay::wayland::selection::primary_selection::{
            clear_primary_selection, current_primary_selection_userdata,
        };

        let dh = self.display_handle.clone();
        {
            let holder = crate::clipboard::Holder::of(
                current_data_device_selection_userdata(&self.seat).as_deref(),
            );
            if super::selection::x11_may_retract(holder) {
                clear_data_device_selection(&dh, &self.seat);
                self.clipboard.offer_ended();
                self.selection_offers
                    .record(SelectionTarget::Clipboard, None);
            }
        }
        {
            let holder = crate::clipboard::Holder::of(
                current_primary_selection_userdata(&self.seat).as_deref(),
            );
            if super::selection::x11_may_retract(holder) {
                clear_primary_selection(&dh, &self.seat);
                self.selection_offers.record(SelectionTarget::Primary, None);
            }
        }
        // Every X11 window this server owned, managed and override-redirect
        // alike — collected first, since closing one mutates both stores
        // the lists are read from. Views first (including ones never placed
        // in the `Space`), then whatever elements remain are the
        // override-redirect ones the registry never knew about.
        let managed: Vec<u32> = self
            .views
            .iter()
            .filter(|view| view.window.x11_surface().is_some())
            .map(|view| view.id)
            .collect();
        for id in managed {
            self.close_managed_view(id);
        }
        let overrides: Vec<X11Surface> = self
            .space
            .elements()
            .filter_map(|element| element.x11_surface().cloned())
            .collect();
        for window in overrides {
            self.close_x11_window(&window);
        }
        self.xwm = None;
        self.xdisplay = None;
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {
        // Nothing yet. As with xdg-shell, a window with no buffer has no title
        // and no size worth telling the shell about.
    }

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    /// The client asked to be shown.
    ///
    /// The rectangle it wants is not the compositor's to grant — the shell
    /// decides — but a mapped X window must have some geometry or the client
    /// waits forever. It gets what it asked for now and the shell's answer a
    /// moment later, which is the same order a Wayland client sees.
    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let fallback = window.last_configure();
        if let Err(e) = window.set_mapped(true) {
            tracing::warn!("could not map an X11 window: {e}");
            return;
        }
        let is_fullscreen = window.is_fullscreen();
        net_wm_state_cache(&window).set(NetWmStateFlags::from_window(&window));
        // `_NET_WM_PID` is supplied by the X client and is not proof of process
        // ownership. Leave identity absent rather than enabling unsafe swallow.
        //
        // A window already in the registry keeps its entry — and its id,
        // which the shell has already been told about. Inserting again made
        // two views for one X window (the second unreachable by surface,
        // the first by id-lookups that find the wrong twin), and neither
        // unmap could close both.
        let id = match self.views.find_by_x11(&window) {
            Some(view) => view.id,
            None => self
                .views
                .insert(Window::new_x11_window(window.clone()), None),
        };
        let target = if is_fullscreen {
            self.views
                .get(id)
                .and_then(|view| {
                    let min = view.min_size();
                    crate::apply::fullscreen_output_geometry(self, &view.window, None).map(|g| {
                        let (w, h) = crate::apply::configure_size((g.size.w, g.size.h), min);
                        Rectangle::new(g.loc, (w, h).into())
                    })
                })
                .unwrap_or(fallback)
        } else {
            fallback
        };
        if let Err(e) = window.configure(target) {
            tracing::warn!("could not configure an X11 window: {e}");
        }
        tracing::debug!("new X11 window, view {id}");
    }

    /// A menu or a tooltip, which places itself.
    ///
    /// Never announced to the shell: it has no frame, no slot and no place in
    /// the layout, and telling the shell about it would put a window frame
    /// around a dropdown.
    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let geometry = window.geometry();
        let element = Window::new_x11_window(window);
        // Mapped without activating. Activating here does not focus the menu —
        // it takes the activated state off every other window, into a pending
        // configure that goes out with whatever is sent next, so the window the
        // menu belongs to greys out while its own menu is open.
        self.space.map_element(element, geometry.loc, false);
        self.needs_render = true;
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.close_x11_window(&window);
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        // Usually already gone from the registry by the time this arrives —
        // the unmap that preceded it closed the view. A window destroyed
        // without an unmap (its client died holding it mapped) arrives
        // here still registered, and was left in `views` and the `Space`
        // for ever: a ghost window no key could reach and no close could
        // name. Closing is idempotent, so both orders take the same path.
        self.close_x11_window(&window);
    }

    /// An X client asking to be moved or resized.
    ///
    /// Answered rather than ignored, because an X client that gets no reply
    /// waits rather than carrying on — unlike a Wayland one, which is why the
    /// xdg-shell side ignores the equivalent. Once a window is placed — or
    /// while it is fullscreen — `last_configure` is authoritative, so returning
    /// early lets Smithay's post-hook `surface.configure(None)` answer with
    /// that exact rectangle without resetting `loc` to `(0, 0)` or reverting a
    /// pending fullscreen resize back to the last committed buffer size.
    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let placed = self
            .views
            .find_by_x11(&window)
            .map(|view| view.placed)
            .unwrap_or(false);
        if placed || window.is_fullscreen() {
            return;
        }
        // An unplaced non-fullscreen window has nothing to keep, so its own
        // idea of its size is better than a zero.
        let mut geometry = window.last_configure();
        if let Some(w) = w {
            geometry.size.w = w.min(MAX_X11_CONFIGURE_DIMENSION) as i32;
        }
        if let Some(h) = h {
            geometry.size.h = h.min(MAX_X11_CONFIGURE_DIMENSION) as i32;
        }
        if let Err(e) = window.configure(geometry) {
            tracing::warn!("could not answer an X11 configure request: {e}");
        }
    }

    /// The window moved itself, which only an override-redirect one may do.
    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        if !window.is_override_redirect() {
            return;
        }
        let element = self
            .space
            .elements()
            .find(|element| element.x11_surface() == Some(&window))
            .cloned();
        if let Some(element) = element {
            self.space.map_element(element, geometry.loc, false);
            self.needs_render = true;
        }
    }

    fn resize_request(&mut self, _xwm: XwmId, window: X11Surface, button: u32, edges: ResizeEdge) {
        let (edge, edges) = x11_resize_edges(edges);
        self.start_x11_drag(
            window,
            button,
            crate::state::DragKind::Resize,
            edges,
            Some(edge),
        );
    }

    /// An X11 client asking to go fullscreen — a game, usually.
    ///
    /// `XwmHandler` gives these an empty default, so leaving them out was not
    /// neutral: every X11 fullscreen request was accepted by the trait and
    /// dropped on the floor. The window kept its frame and the client was never
    /// told otherwise, because nothing set the property back.
    ///
    /// The layout is the shell's, as on the Wayland side. What belongs here is
    /// saying yes to the client and passing the state on.
    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_fullscreen(&window, true);
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_fullscreen(&window, false);
    }

    /// A client changed a property we keep. Most of them are the shell's
    /// business.
    ///
    /// Wine writes `_NET_WM_STATE` directly rather than sending the
    /// ClientMessage EWMH describes, so `fullscreen_request` never fired for
    /// a game: it asked and nothing answered, and it came up inside its
    /// tile. The fork reads the write back and only forwards a value that
    /// actually differs, so none of the compositor's own writes re-arrive
    /// here; what is handed over gets the same answer the request path
    /// gives, because the client has already committed to the state it
    /// wrote.
    ///
    /// The rest reach the same paths an xdg-shell client's changes do. A
    /// title a browser changes while loading used to stop at the X server:
    /// titlebars and taskbars froze at the map title, and — the half that is
    /// not cosmetic — the conservative re-derivation of `capture: false`
    /// rules in `notify_props` never ran, so a window whose title turned
    /// sensitive after map stayed capturable. `TransientFor` drives
    /// `notify_parent`, which is how a dialog opened by an X11 client after
    /// its parent learns it belongs to one.
    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        match property {
            WmWindowProperty::NetWmState => {
                let mut prev = net_wm_state_cache(&window).get();
                if let Some(view) = self.views.find_by_x11(&window) {
                    let id = view.id;
                    prev.hidden = view.minimized;
                    prev = refresh_net_wm_state_flags(
                        prev,
                        self.foreign_management_state.is_fullscreen(id),
                        self.foreign_management_state.is_maximized(id),
                    );
                    net_wm_state_cache(&window).set(prev);
                }
                let next = NetWmStateFlags::from_window(&window);
                let diff = diff_net_wm_state(prev, next);
                if let Some(fullscreen) = diff.fullscreen {
                    self.answer_x11_fullscreen(&window, fullscreen);
                }
                if let Some(maximized) = diff.maximized {
                    self.answer_x11_maximized(&window, maximized);
                }
                if let Some(hidden) = diff.hidden {
                    self.answer_x11_minimized(&window, hidden);
                }
            }
            WmWindowProperty::Title | WmWindowProperty::Class => {
                // `no_auto_hdr` matches on both, so a fullscreen X11 window
                // that retitles or reclasses itself has to re-decide — the
                // same arming `title_changed`/`app_id_changed` do on the xdg
                // side. Without it the decision kept whatever the map-time
                // title said until some unrelated window event.
                self.auto_hdr_pending = true;
                if let Some(surface) = window.wl_surface() {
                    self.notify_props(&surface);
                }
            }
            WmWindowProperty::TransientFor => {
                if let Some(surface) = window.wl_surface() {
                    self.notify_parent(&surface);
                }
            }
            _ => {}
        }
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_maximized(&window, true);
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_maximized(&window, false);
    }

    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_minimized(&window, true);
    }

    fn unminimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_minimized(&window, false);
    }

    /// An X11 client asked to be activated (`_NET_ACTIVE_WINDOW`).
    ///
    /// Smithay routes the EWMH ClientMessage here and the default does
    /// nothing, so `wmctrl -a`, `xdotool windowactivate`, a dialog raising
    /// itself and a game's own activation request were all dropped. Only an
    /// unlocked session with a mapped, shown view is honoured: a background
    /// client does not get to focus-steal behind a lock screen or a window on
    /// another workspace. `focus_view` also restores a minimized window.
    fn active_window_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _timestamp: u32,
        _currently_active_window: Option<X11Surface>,
    ) {
        if self.locked {
            tracing::debug!("ignoring an X11 activation request while the session is locked");
            return;
        }
        let Some(view) = self.views.find_by_x11(&window) else {
            return;
        };
        let id = view.id;
        if !view.mapped || !view.visible {
            return;
        }
        crate::apply::focus_view(self, id);
    }

    /// A client marked a window modal (`_NET_WM_STATE_MODAL`).
    fn modal_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_modal(&window, true);
    }

    fn unmodal_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.answer_x11_modal(&window, false);
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, button: u32) {
        self.start_x11_drag(
            window,
            button,
            crate::state::DragKind::Move,
            (false, false),
            None,
        );
    }

    /// Whether an X client may read the Wayland clipboard.
    ///
    /// Only while an X window holds the keyboard. Any client being able to
    /// read the clipboard whenever it likes is how a clipboard becomes a
    /// side channel, and focus is the only evidence the compositor has that
    /// the user meant this application to have it.
    fn allow_selection_access(&mut self, _xwm: XwmId, _selection: SelectionTarget) -> bool {
        if self.locked {
            return false;
        }
        let Some(focus) = self.seat.get_keyboard().and_then(|k| k.current_focus()) else {
            return false;
        };
        self.space.elements().any(|window| {
            window.x11_surface().is_some()
                && window
                    .wl_surface()
                    .map(|surface| focus.is_surface(&surface))
                    .unwrap_or(false)
        })
    }

    /// An X client is pasting: hand it the Wayland selection.
    ///
    /// The clipboard arm asks the seat who holds the selection first, because
    /// only one holder can be served from the seat's own helper — see
    /// `answer_x11_paste`. Behind the lock screen nothing is served at all:
    /// the Wayland paste path refuses the transfer there (`SelectionHandler:
    /// :send_selection`), and the X side is no exception — the client gets an
    /// empty clipboard and the session behind the lock screen keeps its own.
    /// The early return is at the call rather than in the arm, so the primary
    /// path gets the same refusal. The gate is also in `answer_x11_paste`
    /// itself, for every caller.
    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: std::os::unix::io::OwnedFd,
    ) {
        use smithay::wayland::selection::primary_selection::request_primary_client_selection;

        if self.locked {
            return;
        }
        // The two return different error types, so each is reported where it
        // happens rather than unified into something less specific.
        match selection {
            SelectionTarget::Clipboard => {
                if let Err(e) = self.answer_x11_paste(mime_type, fd) {
                    tracing::warn!("could not hand the clipboard to Xwayland: {e}");
                }
            }
            SelectionTarget::Primary => {
                if let Err(e) = request_primary_client_selection(&self.seat, mime_type, fd) {
                    tracing::warn!("could not hand the primary selection to Xwayland: {e}");
                }
            }
        }
    }

    /// An X client copied something: offer it to Wayland clients.
    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        use smithay::wayland::selection::data_device::{
            current_data_device_selection_userdata, set_data_device_selection,
        };
        use smithay::wayland::selection::primary_selection::{
            current_primary_selection_userdata, set_primary_selection,
        };

        let dh = self.display_handle.clone();
        match selection {
            // Tagged as the X side's, so that a Wayland client pasting is
            // answered by asking the XWM rather than by handing it a
            // clipboard entry that has nothing to do with this selection.
            SelectionTarget::Clipboard => {
                // Who holds the selection now decides what this claim may do
                // with it. An X client that offers no target at all is offering
                // nothing — X allows that, and the empty type list is how it
                // arrives here — so it does not take the clipboard from a paste
                // out of the history, which is still the text the user chose
                // and still something a client can be served. An X client with
                // types really copied something and owns the selection; that is
                // the direction Xwayland exists for.
                let claim = {
                    let holder = crate::clipboard::Holder::of(
                        current_data_device_selection_userdata(&self.seat).as_deref(),
                    );
                    super::selection::x11_claim(holder, &mime_types)
                };
                // Behind the lock screen an X claim must not take the
                // selection — in the `Take` arm it would destroy the live
                // History offer and install over the password box's own
                // selection, the exact mirror of the Wayland capture refusing
                // there. `Keep` still re-asserts below, because that puts the
                // compositor's own types back on the X selection rather than
                // taking anything.
                if !super::selection::x11_claim_gate(self.locked, claim) {
                    return;
                }
                if claim == super::selection::Claim::Keep {
                    // Keeping the offer is not the whole answer: the X server
                    // believes the empty claimant owns CLIPBOARD, and it has
                    // nothing to give — so an X application pasting reads
                    // nothing while a Wayland one still reads the history.
                    // Handing Xwayland the types the compositor is serving
                    // takes the X11 selection back on its behalf.
                    let reassert =
                        super::selection::x11_reassert(claim, &crate::clipboard::offered_mimes());
                    if let Some(mimes) = reassert {
                        if let Some(xwm) = self.xwm.as_mut() {
                            if let Err(e) =
                                xwm.new_selection(SelectionTarget::Clipboard, Some(mimes))
                            {
                                tracing::warn!("could not re-assert the X11 clipboard: {e}");
                            }
                        }
                    }
                    // Buffered only, like every announcement: deliver it so
                    // the X side agrees again now, not at the next unrelated
                    // X event.
                    self.deliver_xwayland_selection();
                    return;
                }
                // The X client holds the selection now, and this path does
                // not go through `SelectionHandler::new_selection` (smithay's
                // compositor-side setter stands outside the Wayland one), so
                // a remote desktop session that was holding the clipboard is
                // told here, with the types this copy offers. The bytes still
                // travel over the X connection, not through the portal.
                let mimes = mime_types.clone();
                set_data_device_selection(
                    &dh,
                    &self.seat,
                    mime_types,
                    crate::clipboard::Owner::Xwayland,
                );
                // An X client owns the clipboard now, so the compositor's own
                // offer — and the paste mark that belonged to it — are gone.
                // The X side takes the selection from here on: this path does
                // not go through `SelectionHandler::new_selection`, which is
                // where a Wayland copy ends the offer.
                self.clipboard.offer_ended();
                // An X client's text belongs in the history like a Wayland
                // client's and a remote session's: read it back through the
                // X connection, or the picker never shows what was copied in
                // an X application and `record`'s dedupe/paste-mark rules
                // never get to see it. Asked for on the next turn of the loop
                // rather than here (`capture_x11_clipboard` posts its own
                // idle), for the same reason the Wayland one is: smithay's
                // compositor-side setter stands outside
                // `SelectionHandler::new_selection`, so a request made now is
                // answered by the previous client and the history would come
                // out one copy behind. Only `Take` reaches here
                // (`x11_capture` refuses `Keep`), and only unlocked
                // (`x11_claim_gate` refused above otherwise, and the explicit
                // `!self.locked` guard keeps the history from gaining anything
                // behind the lock screen), so the capture is never taken
                // while locked.
                if !self.locked {
                    if let Some(mime) = super::selection::x11_capture(claim, &mimes) {
                        self.capture_x11_clipboard(mime);
                    }
                }
                crate::screencast::remote::local_selection_changed(mimes);
            }
            SelectionTarget::Primary => {
                // The same empty-claim rule as the clipboard arm above, and
                // for the same reason: an X client owning PRIMARY with no
                // targets at all must not replace a real Wayland primary
                // selection with an offer that has nothing behind it. Only
                // the compositor's own offer is protected this way —
                // `x11_claim` answers `Keep` for exactly that holder — so a
                // Wayland client's primary is still taken, as the clipboard
                // arm takes a client's clipboard. There is no compositor
                // primary offer to re-assert on the X side (the history is
                // clipboard-only), so the X claim is simply not installed;
                // the next real PRIMARY claim replaces it as usual.
                let claim = {
                    let holder = crate::clipboard::Holder::of(
                        current_primary_selection_userdata(&self.seat).as_deref(),
                    );
                    super::selection::x11_claim(holder, &mime_types)
                };
                // The clipboard arm's lock gate, which this arm omitted: a
                // `Take` behind the lock screen would install the X client's
                // PRIMARY over whatever the lock screen holds, the mirror of
                // the Wayland capture refusing there. `Keep` passes the gate
                // (it installs nothing — there is no compositor primary
                // offer to re-assert, the history being clipboard-only) and
                // is refused on its own terms below, exactly as the clipboard
                // arm's `Keep` is answered without installing anything.
                if !super::selection::x11_claim_gate(self.locked, claim) {
                    return;
                }
                if claim == super::selection::Claim::Keep {
                    return;
                }
                set_primary_selection(
                    &dh,
                    &self.seat,
                    mime_types,
                    crate::clipboard::Owner::Xwayland,
                );
            }
        }
    }

    /// The X client that owned the selection has gone.
    ///
    /// Only cleared if it is still ours: a Wayland client may have taken the
    /// selection since, and clearing then would throw away something the X
    /// side never owned.
    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        use smithay::wayland::selection::data_device::{
            clear_data_device_selection, current_data_device_selection_userdata,
        };
        use smithay::wayland::selection::primary_selection::{
            clear_primary_selection, current_primary_selection_userdata,
        };

        let dh = self.display_handle.clone();
        match selection {
            // Only when the selection is still the X side's. The old test was
            // "any owner at all", and an X client exiting after the user had
            // pasted from the history — which makes the compositor itself the
            // owner — wiped a live selection it had never owned. That question
            // is `x11_may_retract`'s, and it answers "no" for a holder the
            // compositor cannot name as well.
            SelectionTarget::Clipboard => {
                let holder = crate::clipboard::Holder::of(
                    current_data_device_selection_userdata(&self.seat).as_deref(),
                );
                if super::selection::x11_may_retract(holder) {
                    clear_data_device_selection(&dh, &self.seat);
                    // The recorded offer goes with the selection it described,
                    // so a restarted Xwayland is not told, through
                    // `announce_selection_to_xwayland`, about an offer whose
                    // owner has already given it up.
                    self.selection_offers.record(selection, None);
                }
            }
            SelectionTarget::Primary => {
                let holder = crate::clipboard::Holder::of(
                    current_primary_selection_userdata(&self.seat).as_deref(),
                );
                if super::selection::x11_may_retract(holder) {
                    clear_primary_selection(&dh, &self.seat);
                    self.selection_offers.record(selection, None);
                }
            }
        }
    }
}

impl ViewportState {
    /// Close one X11 window wherever it currently lives: a managed view in
    /// the registry, or an override-redirect element in the `Space` with no
    /// registry entry. The one teardown for unmap, destroy-without-unmap,
    /// a destroyed `wl_surface`, and the whole server going away — every
    /// path that used to be a no-op for the shape it did not handle, which
    /// is how a dead X client left its window on screen for the rest of the
    /// session. Idempotent: a window already closed matches neither store.
    pub(crate) fn close_x11_window(&mut self, window: &X11Surface) {
        if let Some(view) = self.views.find_by_x11(window) {
            let id = view.id;
            self.close_managed_view(id);
            return;
        }
        // Override-redirect: in the space but not in the registry.
        let element = self
            .space
            .elements()
            .find(|element| element.x11_surface() == Some(window))
            .cloned();
        if let Some(element) = element {
            self.space.unmap_elem(&element);
            self.needs_render = true;
            let _ = self.refresh_pointer_focus();
            // A menu that closes while it holds the keyboard leaves the
            // seat naming a surface that is no longer drawn: every
            // keystroke after it is dropped until a click moves the
            // focus. The keys go back to the front of the desk, which is
            // the window the menu was opened from. Only when the menu
            // really held them, so a tooltip unmapping takes nothing,
            // and behind a lock screen nothing is taken from the
            // password box.
            if let Some(surface) = window.wl_surface() {
                let held = self
                    .seat
                    .get_keyboard()
                    .and_then(|keyboard| keyboard.current_focus())
                    .is_some_and(|focus| focus.is_surface(&surface));
                if held {
                    self.give_back_popup_keyboard(&surface);
                }
            }
        }
    }

    /// Answer an X client's paste of the clipboard.
    ///
    /// Who holds the selection decides what can be served here, and the seat
    /// is asked the same question `SelectionHandler::send_selection` asks for
    /// a Wayland paste. `request_data_device_client_selection` serves a
    /// *client-owned* offer; for a compositor-owned one it answers
    /// `SelectionRequestError::ServerSideSelection` and drops the fd, so the
    /// transfer Xwayland is waiting on reads EOF and the X paste fails with
    /// nothing in it — which is what a picked history entry used to do, while
    /// the same entry pasted into a Wayland client worked. The history's
    /// bytes are already in memory, so they are served from there; every other
    /// holder is a client's to send, and the seat does that.
    fn answer_x11_paste(
        &mut self,
        mime_type: String,
        fd: std::os::unix::io::OwnedFd,
    ) -> Result<(), smithay::wayland::selection::data_device::SelectionRequestError> {
        use smithay::wayland::selection::data_device::{
            current_data_device_selection_userdata, request_data_device_client_selection,
        };

        let holder = crate::clipboard::Holder::of(
            current_data_device_selection_userdata(&self.seat).as_deref(),
        );
        // Behind the lock screen, a transfer that puts the clipboard text in
        // the X client's hands serves nothing — the Wayland path refuses it
        // there (`SelectionHandler::send_selection`). The history arm is the
        // one that reads from memory; refusing here covers it along with the
        // client-owned path the seat would otherwise finish. `answer_x11_paste`
        // asks again through `x11_paste_gate`, so this also covers any caller
        // that reaches it without coming through `send_selection`.
        match super::selection::x11_paste_gate(self.locked, holder) {
            super::selection::X11SelectionGate::Refuse => {
                // Closing the fd is the refusal: Xwayland reads EOF and the
                // X paste is empty rather than an error, as a Wayland paste
                // behind the lock screen is.
                drop(fd);
                return Ok(());
            }
            super::selection::X11SelectionGate::ServeHistoryText => {
                // A cleared history with the offer still standing is the one case
                // with nothing to send: the paste is answered with an empty
                // transfer, as a Wayland paste out of a cleared history is.
                // Falling through instead would only re-derive the refusal below.
                if let Some(text) = super::selection::paste_text(&self.clipboard) {
                    crate::clipboard::serve(text, fd);
                }
                return Ok(());
            }
            super::selection::X11SelectionGate::AnswerFromX => {}
        }
        request_data_device_client_selection(&self.seat, mime_type, fd)
    }

    /// Start a pointer operation requested through `_NET_WM_MOVERESIZE`.
    ///
    /// X11 supplies no Wayland serial here. The active implicit grab is the
    /// authority instead: its focus and Linux button must exactly match the X
    /// window and raw X button named by the request. This prevents an X client
    /// from moving another window or manufacturing a drag without a press.
    fn start_x11_drag(
        &mut self,
        window: X11Surface,
        button: u32,
        kind: crate::state::DragKind,
        edges: (bool, bool),
        edge: Option<&'static str>,
    ) {
        if self.locked {
            return;
        }
        if self.pointer_drag.is_some() {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(start_data) = pointer.grab_start_data() else {
            return;
        };
        if !x11_button_matches(button, start_data.button) {
            return;
        }
        let Some(surface) = window.wl_surface() else {
            return;
        };
        if !start_data
            .focus
            .as_ref()
            .is_some_and(|(focus, _)| focus == &surface)
        {
            return;
        }
        let Some(id) = self
            .views
            .find_by_surface(&surface)
            .filter(|view| {
                view.mapped && !view.minimized && view.window.x11_surface() == Some(&window)
            })
            .map(|view| view.id)
        else {
            return;
        };

        self.pointer_drag = Some(crate::state::PointerDrag {
            id,
            button: start_data.button,
            kind,
            edges,
            edge,
            last: pointer.current_location(),
            pending: (0.0, 0.0),
            sent: None,
            client_requested: true,
        });
        pointer.set_grab(
            self,
            super::xdg_shell::ClientDragGrab::x11(start_data),
            SERIAL_COUNTER.next_serial(),
            Focus::Clear,
        );
    }

    /// Grant an X11 fullscreen request and tell the shell.
    ///
    /// The property has to be set back on the window whatever the shell then
    /// does with the layout: it is how the client learns the request was
    /// granted, and a toolkit that never sees it changed goes on drawing its
    /// own decorations over a window it believes is still framed.
    fn answer_x11_fullscreen(&mut self, window: &X11Surface, fullscreen: bool) {
        if let Err(e) = window.set_fullscreen(fullscreen) {
            tracing::warn!("could not set fullscreen on an X11 window: {e}");
            return;
        }
        net_wm_state_cache(window).update(|flags| flags.fullscreen = fullscreen);
        let Some(view) = self.views.find_by_x11(window) else {
            // Not mapped/inserted yet, so no view and nothing announced. The
            // state is on the window now and `map_window_request` /
            // `wants_fullscreen` read it back when the window is mapped.
            return;
        };
        let (id, mapped) = (view.id, view.mapped);
        self.foreign_management_state.set_state(
            id,
            self.focused == id,
            self.view_is_maximized(id),
            self.view_is_minimized(id),
            fullscreen,
        );
        // Resized before the shell hears about it (and even if `wl_surface`
        // association is still in flight): `view_layout` will not configure
        // this window while it is fullscreen, so this is where the covering
        // rectangle is sent. See `crate::apply::configure_x11_fullscreen`.
        if fullscreen {
            crate::apply::configure_x11_fullscreen(self, id);
        }
        if mapped {
            self.notify_fullscreen(id, fullscreen);
        }
    }

    fn answer_x11_maximized(&mut self, window: &X11Surface, maximized: bool) {
        if let Err(e) = window.set_maximized(maximized) {
            tracing::warn!("could not set maximized on an X11 window: {e}");
            return;
        }
        net_wm_state_cache(window).update(|flags| flags.maximized = maximized);
        let Some(view) = self.views.find_by_x11(window) else {
            return;
        };
        let (id, mapped) = (view.id, view.mapped);
        self.foreign_management_state.set_state(
            id,
            self.focused == id,
            maximized,
            self.view_is_minimized(id),
            self.view_is_fullscreen(id),
        );
        if mapped {
            self.notify_maximized(id, maximized);
        }
    }

    fn answer_x11_minimized(&mut self, window: &X11Surface, minimized: bool) {
        let Some(view) = self.views.find_by_x11(window) else {
            if let Err(e) = window.set_hidden(minimized) {
                tracing::warn!("could not set hidden state on an X11 window: {e}");
                return;
            }
            net_wm_state_cache(window).update(|flags| flags.hidden = minimized);
            return;
        };
        let (id, mapped) = (view.id, view.mapped);
        if !crate::apply::set_view_minimized(self, id, minimized) {
            return;
        }
        net_wm_state_cache(window).update(|flags| flags.hidden = minimized);
        if mapped {
            self.notify_minimized(id, minimized);
        }
        // A client deiconifying itself (WM_CHANGE_STATE NormalState or
        // clearing `_NET_WM_STATE_HIDDEN`) restores the window; with the
        // keyboard empty it has to come back focused, or typing lands on the
        // shell page until the user clicks it. Only when nothing else holds
        // focus and the session is unlocked, so a deiconify cannot steal focus
        // from a window or launcher the user just chose. `visible` is not
        // checked: the shell hides a minimized window with `view.visible
        // false` and shows it again through the layout that follows this
        // message, asynchronously, so at this moment it is still false for the
        // window being restored.
        let restore_focus = !minimized && !self.locked;
        if restore_focus && self.focused == crate::views::NO_VIEW && mapped {
            crate::apply::focus_view(self, id);
        }
    }

    /// Acknowledge `_NET_WM_STATE_MODAL` on an X11 window.
    ///
    /// Smithay's default hooks do nothing, so a dialog asking to be modal was
    /// never told its state was accepted and `is_modal()` stayed false. The
    /// state is the window manager's to set back; layout and stacking stay the
    /// shell's business.
    fn answer_x11_modal(&mut self, window: &X11Surface, modal: bool) {
        if self.locked {
            return;
        }
        if let Err(e) = window.set_modal(modal) {
            tracing::warn!("could not set modal state on an X11 window: {e}");
        }
    }
}

/// Compare `_NET_WM_MOVERESIZE`'s X button number with Smithay's Linux code.
fn x11_button_matches(x11: u32, linux: u32) -> bool {
    let converted = match x11 {
        1 => Some(0x110), // BTN_LEFT
        2 => Some(0x112), // BTN_MIDDLE
        3 => Some(0x111), // BTN_RIGHT
        // X buttons 4-7 are wheel directions, not held pointer buttons.
        8.. => x11.checked_sub(8).and_then(|n| n.checked_add(0x113)),
        _ => None,
    };
    converted == Some(linux)
}

fn x11_resize_edges(edge: ResizeEdge) -> (&'static str, (bool, bool)) {
    match edge {
        ResizeEdge::Top => ("top", (false, true)),
        ResizeEdge::TopLeft => ("top-left", (true, true)),
        ResizeEdge::TopRight => ("top-right", (false, true)),
        ResizeEdge::Bottom => ("bottom", (false, false)),
        ResizeEdge::BottomLeft => ("bottom-left", (true, false)),
        ResizeEdge::BottomRight => ("bottom-right", (false, false)),
        ResizeEdge::Left => ("left", (true, false)),
        ResizeEdge::Right => ("right", (false, false)),
    }
}

#[cfg(test)]
mod selection_tests {
    use std::io::Read as _;
    use std::os::unix::io::OwnedFd;
    use std::time::Duration;

    use smithay::wayland::selection::data_device::{
        set_data_device_selection, SelectionRequestError,
    };

    use super::*;

    fn test_state() -> ViewportState {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        ViewportState::new(&mut event_loop, display, None, false).expect("state")
    }

    /// The compositor's own offer, installed the way a pick installs it.
    fn offer_history(state: &mut ViewportState) {
        let dh = state.display_handle.clone();
        set_data_device_selection(
            &dh,
            &state.seat,
            crate::clipboard::offered_mimes(),
            crate::clipboard::Owner::History,
        );
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        smithay::reexports::rustix::pipe::pipe().expect("pipe")
    }

    /// What the paster reads off its end of the pipe.
    ///
    /// Read to EOF on a thread because the writer end lives on the clipboard's
    /// own thread: EOF is the writer closing it, and nothing arrives before
    /// that. `None` is a read that failed rather than an empty paste.
    fn read_paste(read: OwnedFd) -> Option<String> {
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = done.send(
                std::fs::File::from(read)
                    .read_to_string(&mut text)
                    .map(|_| text),
            );
        });
        wait.recv_timeout(Duration::from_secs(10))
            .expect("the transfer never finished")
            .ok()
    }

    /// A picked entry is in memory, and an X paste of it gets the text.
    #[test]
    fn a_paste_out_of_the_history_is_served_the_picked_text() {
        let mut state = test_state();
        state.clipboard.record("the older copy".to_owned());
        state.clipboard.record("the newer copy".to_owned());
        let picked = state.clipboard.entries()[1].id;
        state
            .clipboard
            .take(picked)
            .expect("the entry the picker answered with");
        offer_history(&mut state);

        let (read, write) = pipe();
        let result = state.answer_x11_paste("UTF8_STRING".to_owned(), write);
        assert!(result.is_ok(), "the history is served here: {result:?}");
        assert_eq!(
            read_paste(read).as_deref(),
            Some("the older copy"),
            "the X client is handed the entry the user picked"
        );
    }

    /// A client's own selection is not the compositor's to serve: the paste
    /// still goes to the seat, which is what already worked.
    #[test]
    fn a_paste_of_a_clients_own_selection_is_left_to_the_seat() {
        let mut state = test_state();
        state.clipboard.record("the history".to_owned());

        let (read, write) = pipe();
        let result = state.answer_x11_paste("UTF8_STRING".to_owned(), write);
        assert!(
            matches!(result, Err(SelectionRequestError::NoSelection)),
            "this test's client offers nothing, so the seat says so: {result:?}"
        );
        assert_eq!(
            read_paste(read).as_deref(),
            Some(""),
            "and the history is not handed over in its place"
        );
    }
}

#[cfg(test)]
mod drag_tests {
    use super::*;

    #[test]
    fn x11_resize_edges_preserve_all_requested_directions() {
        assert_eq!(x11_resize_edges(ResizeEdge::Top), ("top", (false, true)));
        assert_eq!(
            x11_resize_edges(ResizeEdge::TopLeft),
            ("top-left", (true, true))
        );
        assert_eq!(
            x11_resize_edges(ResizeEdge::TopRight),
            ("top-right", (false, true))
        );
        assert_eq!(
            x11_resize_edges(ResizeEdge::Bottom),
            ("bottom", (false, false))
        );
        assert_eq!(
            x11_resize_edges(ResizeEdge::BottomLeft),
            ("bottom-left", (true, false))
        );
        assert_eq!(
            x11_resize_edges(ResizeEdge::BottomRight),
            ("bottom-right", (false, false))
        );
        assert_eq!(x11_resize_edges(ResizeEdge::Left), ("left", (true, false)));
        assert_eq!(
            x11_resize_edges(ResizeEdge::Right),
            ("right", (false, false))
        );
    }

    #[test]
    fn x11_buttons_match_only_held_linux_buttons() {
        assert!(x11_button_matches(1, 0x110));
        assert!(x11_button_matches(2, 0x112));
        assert!(x11_button_matches(3, 0x111));
        assert!(x11_button_matches(8, 0x113));
        assert!(x11_button_matches(9, 0x114));
        assert!(!x11_button_matches(0, 0x110));
        assert!(!x11_button_matches(4, 0x113));
        assert!(!x11_button_matches(1, 0x111));
        assert!(!x11_button_matches(u32::MAX, 0x110));
    }

    #[test]
    fn an_empty_claim_gets_the_x11_selection_back() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn new_selection(")
            .expect("the X selection handler in xwayland.rs");
        let end = src[start..]
            .find("fn cleared_selection(")
            .expect("cleared_selection after it");
        let body = &src[start..start + end];

        assert!(
            body.contains("x11_reassert"),
            "a kept claim has to hand the compositor's types back to Xwayland, \
             or the X side is left owned by a claimant with nothing behind it"
        );
        assert!(
            body.contains("new_selection(SelectionTarget::Clipboard"),
            "which is the call that takes the X11 selection back"
        );
    }

    #[test]
    fn x11_primary_empty_claim_keeps_the_history() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("SelectionTarget::Primary => {")
            .expect("the primary arm of the X selection handler");
        let end = src[start..]
            .find("fn cleared_selection(")
            .expect("cleared_selection after it");
        let body = &src[start..start + end];
        assert!(
            body.contains("x11_claim"),
            "an empty X PRIMARY claim is judged by the same rule as the clipboard"
        );
        assert!(
            body.contains("Claim::Keep"),
            "and a kept claim is not installed over the live selection"
        );
    }

    #[test]
    fn the_primary_arm_answers_to_the_lock_gate() {
        // The clipboard arm refuses a `Take` while locked through
        // `x11_claim_gate`; the PRIMARY arm installed the X client's
        // selection unconditionally, so a locked session's primary could be
        // taken from behind the lock screen. Slice from the xwm handler's
        // own `new_selection` so the clipboard arm's gate cannot stand in
        // for the primary one.
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let from = src.find("fn new_selection(").expect("xwm new_selection");
        let arm = from
            + src[from..]
                .find("SelectionTarget::Primary => {")
                .expect("primary arm");
        let end = src[arm..].find("fn cleared_selection(").expect("arm end");
        let body = &src[arm..arm + end];
        assert!(
            body.contains("x11_claim_gate(self.locked, claim)"),
            "the PRIMARY arm takes a claim only through the lock gate"
        );
    }

    #[test]
    fn x_windows_close_on_disconnect_destroy_and_duplicate_map() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        // Disconnect closes what the registry and the Space hold, before the
        // manager id is dropped.
        let from = src.find("fn disconnected(").expect("disconnected");
        let end = src[from..]
            .find("\n    fn new_window(")
            .expect("disconnected end");
        let body = &src[from..from + end];
        for needle in ["close_managed_view(id)", "close_x11_window(&window)"] {
            assert!(
                body.contains(needle),
                "disconnected closes its windows: {needle}"
            );
        }
        // A destroy that arrives without an unmap takes the same closing path.
        let from = src.find("fn destroyed_window(").expect("destroyed_window");
        let end = src[from..]
            .find("\n    fn configure_request(")
            .expect("destroyed end");
        let body = &src[from..from + end];
        assert!(
            body.contains("close_x11_window(&window)"),
            "destroyed_window is no longer a no-op"
        );
        // A second map request for a window already in the registry reuses
        // its entry instead of inserting a twin for it.
        let from = src
            .find("fn map_window_request(")
            .expect("map_window_request");
        let end = src[from..]
            .find("\n    fn mapped_override_redirect_window(")
            .expect("map end");
        let body = &src[from..from + end];
        assert!(
            body.contains("find_by_x11(&window)"),
            "map_window_request looks the window up before inserting it"
        );
        // Title/class changes re-arm the auto-HDR decision, as the xdg hooks do.
        let from = src.find("fn property_notify(").expect("property_notify");
        let end = src[from..]
            .find("\n    fn maximize_request(")
            .expect("property_notify end");
        let body = &src[from..from + end];
        assert!(
            body.contains("self.auto_hdr_pending = true"),
            "a title/class change re-decides no_auto_hdr"
        );
    }

    #[test]
    fn x11_copies_are_read_back_into_the_history() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn new_selection(")
            .expect("the X selection handler in xwayland.rs");
        let end = src[start..]
            .find("fn cleared_selection(")
            .expect("cleared_selection after it");
        let body = &src[start..start + end];
        assert!(
            body.contains("capture_x11_clipboard"),
            "a copy made in an X client is read back for the history"
        );
        assert!(
            body.contains("!self.locked"),
            "and not while the session is locked"
        );
    }

    #[test]
    fn disconnected_clears_x_owned_selections() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn disconnected(")
            .expect("the X connection-lost hook");
        let end = src[start..]
            .find("fn new_window(")
            .expect("new_window after it");
        let body = &src[start..start + end];
        for wanted in [
            "clear_data_device_selection",
            "clear_primary_selection",
            "self.xwm = None",
            "self.xdisplay = None",
        ] {
            assert!(body.contains(wanted), "disconnected must {wanted}");
        }
    }

    #[test]
    fn a_reasserted_claim_is_flushed_immediately() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn new_selection(")
            .expect("the X selection handler in xwayland.rs");
        let end = src[start..]
            .find("fn cleared_selection(")
            .expect("cleared_selection after it");
        let body = &src[start..start + end];
        assert!(
            body.contains("deliver_xwayland_selection()"),
            "the re-asserted X11 selection is delivered, not left buffered"
        );
    }

    #[test]
    fn configure_request_preserves_last_configure_for_placed_or_fullscreen() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn configure_request(")
            .expect("configure_request in xwayland.rs");
        let end = src[start..]
            .find("fn configure_notify(")
            .expect("configure_notify after configure_request");
        let body = &src[start..start + end];
        assert!(
            body.contains("if placed || window.is_fullscreen()"),
            "placed or fullscreen X11 windows must keep last_configure on ConfigureRequest"
        );
        assert!(
            !body.contains("window.geometry()"),
            "configure_request must not overwrite last_configure with window.geometry()"
        );
    }

    #[test]
    fn net_wm_state_diff_only_reports_real_transitions() {
        let base = NetWmStateFlags {
            fullscreen: true,
            maximized: false,
            hidden: false,
        };
        // Unrelated atom write (e.g. DEMANDS_ATTENTION): no state changed.
        assert_eq!(
            diff_net_wm_state(base, base),
            NetWmStateDiff {
                fullscreen: None,
                maximized: None,
                hidden: None,
            }
        );
        // Simultaneous maximize + hide while fullscreen stays unchanged.
        let next = NetWmStateFlags {
            fullscreen: true,
            maximized: true,
            hidden: true,
        };
        assert_eq!(
            diff_net_wm_state(base, next),
            NetWmStateDiff {
                fullscreen: None,
                maximized: Some(true),
                hidden: Some(true),
            }
        );
        // Bitflag cache roundtrip preserves all three flags.
        let cache = NetWmStateCache::default();
        cache.set(next);
        assert_eq!(cache.get(), next);
        cache.update(|flags| flags.fullscreen = false);
        assert_eq!(
            cache.get(),
            NetWmStateFlags {
                fullscreen: false,
                maximized: true,
                hidden: true,
            }
        );
    }

    #[test]
    fn shell_initiated_state_stays_in_sync_before_net_wm_state_notify() {
        // A shell-initiated fullscreen/maximize goes through `apply/view.rs`,
        // which writes the X11 surface and `ForeignToplevelState` without
        // touching `NetWmStateCache`.
        let cache = NetWmStateCache::default();
        let stale = cache.get();
        assert!(!stale.fullscreen && !stale.maximized);

        // property_notify refreshes `prev` from the foreign-toplevel getters
        // before diffing. An unrelated atom write while fullscreen stays true
        // must not look like a transition...
        let refreshed = refresh_net_wm_state_flags(stale, Some(true), Some(false));
        let next = NetWmStateFlags {
            fullscreen: true,
            maximized: false,
            hidden: false,
        };
        assert_eq!(diff_net_wm_state(refreshed, next).fullscreen, None);
        // ...and a client leaving the shell-granted fullscreen must not be
        // suppressed by a stale `false` in the cache.
        let next = NetWmStateFlags {
            fullscreen: false,
            maximized: false,
            hidden: false,
        };
        assert_eq!(diff_net_wm_state(refreshed, next).fullscreen, Some(false));

        // The same pair of mistakes for maximized.
        let refreshed = refresh_net_wm_state_flags(stale, Some(false), Some(true));
        let next = NetWmStateFlags {
            fullscreen: false,
            maximized: true,
            hidden: false,
        };
        assert_eq!(diff_net_wm_state(refreshed, next).maximized, None);
        let next = NetWmStateFlags {
            fullscreen: false,
            maximized: false,
            hidden: false,
        };
        assert_eq!(diff_net_wm_state(refreshed, next).maximized, Some(false));

        // No foreign entry (pre-view window) leaves the cache's own flags alone.
        assert_eq!(refresh_net_wm_state_flags(stale, None, None), stale);

        // property_notify actually consults both getters.
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src.find("fn property_notify(").expect("property_notify");
        let end = src[start..]
            .find("\n    fn maximize_request(")
            .expect("property_notify end");
        let body = &src[start..start + end];
        assert!(body.contains("self.foreign_management_state.is_fullscreen(id)"));
        assert!(body.contains("self.foreign_management_state.is_maximized(id)"));
    }

    #[test]
    fn net_wm_state_property_notify_diffs_and_handles_all_three_states() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);

        let start = src.find("fn property_notify(").expect("property_notify");
        let end = src[start..]
            .find("\n    fn maximize_request(")
            .expect("property_notify end");
        let body = &src[start..start + end];
        for needle in [
            "diff_net_wm_state(prev, next)",
            "prev.hidden = view.minimized;",
            "if let Some(fullscreen) = diff.fullscreen",
            "self.answer_x11_fullscreen(&window, fullscreen)",
            "if let Some(maximized) = diff.maximized",
            "self.answer_x11_maximized(&window, maximized)",
            "if let Some(hidden) = diff.hidden",
            "self.answer_x11_minimized(&window, hidden)",
        ] {
            assert!(
                body.contains(needle),
                "property_notify must contain {needle}"
            );
        }

        let map_start = src
            .find("fn map_window_request(")
            .expect("map_window_request");
        let map_end = src[map_start..]
            .find("\n    fn mapped_override_redirect_window(")
            .expect("map_window_request end");
        let map_body = &src[map_start..map_start + map_end];
        assert!(
            map_body
                .contains("net_wm_state_cache(&window).set(NetWmStateFlags::from_window(&window))"),
            "map_window_request must seed NetWmStateCache"
        );
    }

    #[test]
    fn start_x11_drag_refuses_when_locked() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src.find("fn start_x11_drag(").expect("start_x11_drag");
        let end = src[start..]
            .find("\n    /// Grant an X11 fullscreen request")
            .expect("start_x11_drag end");
        let body = &src[start..start + end];
        let lock_idx = body
            .find("if self.locked {\n            return;\n        }")
            .expect("lock guard at top of start_x11_drag");
        let drag_idx = body
            .find("if self.pointer_drag.is_some()")
            .expect("pointer_drag check after lock guard");
        assert!(
            lock_idx < drag_idx,
            "start_x11_drag must return early when locked before touching drag state"
        );
    }

    /// Client-driven unminimize restores focus only when the seat has none and
    /// the session is unlocked, so a deiconify cannot steal focus from a window
    /// or launcher the user just focused.
    #[test]
    fn client_unminimize_restores_focus_only_when_empty_and_unlocked() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn answer_x11_minimized(")
            .expect("answer_x11_minimized");
        let end = src[start..]
            .find("\n}\n\n/// Compare")
            .expect("answer_x11_minimized end");
        let body = &src[start..start + end];
        assert!(
            body.contains("!minimized && !self.locked"),
            "only an unlocked unminimize may restore focus"
        );
        assert!(
            body.contains("self.focused == crate::views::NO_VIEW"),
            "and only when nothing holds the keyboard"
        );
        assert!(
            body.contains("crate::apply::focus_view(self, id)"),
            "the restored X11 window takes the keyboard back"
        );
    }

    #[test]
    fn answer_x11_maximized_and_minimized_use_find_by_x11() {
        let src = include_str!("xwayland.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        for (name, end_marker) in [
            ("fn answer_x11_maximized(", "\n    fn answer_x11_minimized("),
            ("fn answer_x11_minimized(", "\n}\n\n/// Compare"),
        ] {
            let start = src.find(name).expect(name);
            let end = src[start..].find(end_marker).expect(end_marker);
            let body = &src[start..start + end];
            assert!(
                body.contains("self.views.find_by_x11(window)"),
                "{name} must look up the view via find_by_x11"
            );
            assert!(
                !body.contains("find_by_surface"),
                "{name} must not require wl_surface association"
            );
        }
    }
}
