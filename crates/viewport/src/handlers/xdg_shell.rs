// SPDX-License-Identifier: GPL-3.0-or-later
//
// xdg-shell. Ports src/xdg_shell.c.
//
// The shell owns every rectangle, so client move/resize grabs forward pointer
// deltas to it rather than changing Smithay's Space directly.

use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, PopupKeyboardGrab, PopupKind,
    PopupPointerGrab, PopupUngrabStrategy, Window,
};
use smithay::backend::input::ButtonState;
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent,
    GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
    GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
    GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerInnerHandle,
    RelativeMotionEvent,
};
use smithay::input::Seat;
use smithay::reexports::wayland_server::protocol::wl_seat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource as _;
use smithay::utils::{Logical, Point, Rectangle, Serial};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;

use viewport_ipc::Event;

use crate::state::ViewportState;

/// xdg-dialog-v1.
///
/// Nothing to do on the change itself: the hint is kept in the toplevel's role
/// attributes by Smithay, and it is read when a window is first laid out. What
/// this trait being implemented buys is the global existing at all — without it
/// no client can set the hint, and a dialog is only ever inferred from having a
/// parent.
impl smithay::wayland::shell::xdg::dialog::XdgDialogHandler for ViewportState {}

impl XdgShellHandler for ViewportState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    /// A client answered its liveness ping. Smithay has already checked the
    /// serial; this takes down the not-responding dialog of any of its windows
    /// that had been flagged. See `crate::anr`.
    fn client_pong(&mut self, client: smithay::wayland::shell::xdg::ShellClient) {
        self.anr_pong(&client);
    }

    /// A window exists, but nothing is told about it yet.
    ///
    /// It is deliberately not mapped into the `Space`: the compositor has no
    /// layout policy, so until the shell answers `view.added` with a
    /// `view.layout` there is no rectangle this window could legitimately
    /// occupy. The announcement itself waits for the first buffer — see
    /// `announce_if_newly_mapped`.
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // The desktop itself, when it is being drawn by a process rather than
        // by an engine inside this one. It is not a window: it is not tiled,
        // not announced to the shell as something to lay out, not listed in a
        // taskbar and not offered as a screen-share source.
        if self.is_shell_client(surface.wl_surface()) {
            self.adopt_shell_toplevel(surface);
            return;
        }
        // The wallpaper terminal, for the same reasons and one more: a window
        // can be focused, and this one must never be. Registering it as a view
        // is the only thing that would make a keystroke reachable — see
        // `crate::background`.
        if self.is_background_client(surface.wl_surface()) {
            self.adopt_background_toplevel(surface);
            return;
        }
        let process = surface
            .wl_surface()
            .client()
            .and_then(|client| client.get_credentials(&self.display_handle).ok())
            .and_then(|credentials| u32::try_from(credentials.pid).ok())
            .and_then(crate::views::ProcessIdentity::for_pid);
        let window = Window::new_wayland_window(surface);
        let id = self.views.insert(window, process);
        tracing::debug!("new toplevel, view {id}");
    }

    /// A client asking to go fullscreen — a game starting, a video going
    /// full-screen.
    ///
    /// Answered whether or not it is honoured, as in `src/xdg_shell.c:233`:
    /// the protocol requires a configure in reply, and a client that never
    /// gets one waits for it. A game that asked at startup and was ignored
    /// comes up in a window, which is what this build did — there was no
    /// handler at all, so the request reached nothing.
    ///
    /// The layout itself is the shell's, so the state goes there as the same
    /// command C sends and comes back as an ordinary rectangle.
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
    ) {
        self.answer_fullscreen(&surface, true, output.as_ref());
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.answer_fullscreen(&surface, false, None);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.answer_maximized(&surface, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.answer_maximized(&surface, false);
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        self.start_xdg_drag(
            surface,
            seat,
            serial,
            crate::state::DragKind::Move,
            (false, false),
            None,
        );
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let Some((edge, edges)) = xdg_resize_edges(edges) else {
            return;
        };
        self.start_xdg_drag(
            surface,
            seat,
            serial,
            crate::state::DragKind::Resize,
            edges,
            Some(edge),
        );
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        let Some(id) = self
            .views
            .find_by_surface(surface.wl_surface())
            .map(|view| view.id)
        else {
            if crate::shell_client::initial_configure_sent(&surface) {
                surface.send_configure();
            }
            return;
        };
        let mapped = self.views.get(id).is_some_and(|view| view.mapped);
        crate::apply::set_view_minimized(self, id, true);
        // xdg-shell has no minimized state enum, but still requires an answer.
        if crate::shell_client::initial_configure_sent(&surface) {
            surface.send_configure();
        }
        if mapped {
            self.notify_minimized(id, true);
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if self.shell_toplevel_destroyed(surface.wl_surface()) {
            return;
        }
        if self.background_toplevel_destroyed(surface.wl_surface()) {
            return;
        }
        let Some(id) = self
            .views
            .find_by_surface(surface.wl_surface())
            .map(|view| view.id)
        else {
            return;
        };
        self.close_managed_view(id);
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        crate::layer::clear_owner(surface.wl_surface());
        crate::layer::clear_popup(surface.wl_surface());
        // A menu that dies holding the keyboard — its client crashed, or the
        // grab ended under it — would otherwise leave the seat naming a dead
        // surface and drop every keystroke until a click moved the focus.
        self.give_back_popup_keyboard(surface.wl_surface());
        self.needs_render = true;
        let _ = self.refresh_pointer_focus();
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        // `no_auto_hdr` matches on the title, so a title the client changes
        // while it is fullscreen can claim or release the deny without any
        // other window event to arm the re-decision.
        self.auto_hdr_pending = true;
        self.notify_props(surface.wl_surface());
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        // The same for the app id: it is one of the three facts the deny
        // matches on.
        self.auto_hdr_pending = true;
        self.notify_props(surface.wl_surface());
    }

    /// The window this one is a dialog of has changed, or been named at last.
    ///
    /// The second is the case that matters. A dialog an application opens
    /// itself has its parent set before it ever commits, so `view.added`
    /// carries it. A dialog that comes from somewhere else does not: a file
    /// chooser is the portal's window, in another process, and the parent
    /// arrives over xdg-foreign — an export, an import, and a `set_parent_of`
    /// — well after the window has mapped and been announced. Smithay routes
    /// that through here (`xdg_foreign::handlers`), which is why this is the
    /// only place the shell can learn it, and without it a portal dialog is a
    /// window belonging to nothing that a layout can only put in the middle of
    /// the screen and hope.
    fn parent_changed(&mut self, surface: ToplevelSurface) {
        self.notify_parent(surface.wl_surface());
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        tracing::debug!("popup: created");
        self.unconstrain_popup(&surface);
        // Not discarded: a popup that fails to be tracked is in no manager, so
        // nothing draws it and nothing finds it under the pointer — and the
        // client is told nothing either, so the menu simply never appears.
        if let Err(e) = self.popups.track_popup(PopupKind::Xdg(surface.clone())) {
            tracing::warn!("popup: could not be tracked: {e}");
        }
        // A submenu of a layer popup arrives here, not in the layer hook:
        // only the popup directly on the layer surface goes through
        // `zwlr_layer_surface.get_popup`. Its parent is the popup above it,
        // which the layer hook already gave the layer surface's owner (and
        // registered as a layer popup), so inheriting from that parent is
        // what gives this one an owner at all. Without it the nested popup
        // is invisible to every owner-keyed path — its commits are not
        // recognised as layer commits, its geometry never enters the hit
        // test, and its fractional scale is the first output's.
        if let Some(parent) = surface.get_parent_surface() {
            if crate::layer::inherit_owner(surface.wl_surface(), &parent) {
                crate::layer::register_popup(&surface);
            }
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    /// A menu taking the pointer and the keyboard while it is open.
    ///
    /// Without this a menu opens and the click that would have chosen an entry
    /// goes to whatever is underneath, which dismisses it: a Firefox menu that
    /// appears and cannot be used. The grab is also what closes a menu when
    /// something else is clicked, and what makes Escape reach it.
    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        // A menu opened after the session locked must not take the keyboard.
        // The popup is not drawn under the lock, but its grab would still
        // receive keys — and Smithay's popup grab ignores the lock's later
        // `set_focus` — so the request is refused outright while locked.
        if self.locked {
            tracing::debug!("popup: refusing a grab while the session is locked");
            return;
        }
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            tracing::debug!("popup: grab refused, no root surface");
            return;
        };

        let grab = self
            .popups
            .grab_popup(root.clone().into(), kind, &seat, serial);
        let mut grab = match grab {
            Ok(grab) => grab,
            Err(e) => {
                tracing::debug!("popup: grab refused: {e}");
                return;
            }
        };

        // Every refusal below is decided before either seat grab is
        // installed. Installing the keyboard grab first and only then
        // discovering the pointer grab is not ours to take left that grab
        // in place with the keyboard focused on a popup that was never
        // granted the pointer — `PopupGrab::ungrab` dismisses the popup
        // tree but does not unset a seat grab already installed, so the
        // stolen focus stood until the next keypress happened to clear it.
        //
        // The serial is asked about here too, not only when another grab is
        // active. The protocol requires it to name the user action the
        // popup answers (a button press, a key, a touch), and with no grab
        // active nothing in the old path checked it at all: any unfocused
        // client could grab the keyboard and pointer with an arbitrary
        // serial. A grab that follows an existing one needs no fresh
        // serial — a submenu legitimately carries the serial that opened
        // its parent — but a grab from nowhere needs a recent user-action
        // serial *and* a seat whose focus already belongs to this popup's
        // client, never a serial merely guessed at.
        let previous = grab.previous_serial();
        let keyboard = seat.get_keyboard();
        let pointer = seat.get_pointer();
        let follows_keyboard = keyboard
            .as_ref()
            .is_some_and(|kb| kb.has_grab(serial) || kb.has_grab(previous.unwrap_or(serial)));
        let follows_pointer = pointer.as_ref().is_some_and(|pointer| {
            pointer.has_grab(serial) || pointer.has_grab(previous.unwrap_or(grab.serial()))
        });
        let keyboard_ok = keyboard
            .as_ref()
            .is_none_or(|kb| !kb.is_grabbed() || follows_keyboard);
        let pointer_ok = pointer
            .as_ref()
            .is_none_or(|pointer| !pointer.is_grabbed() || follows_pointer);
        let fresh_serial = u32::from(serial) != 0 && self.user_action_serial_valid(serial);
        let client_active = popup_grab_client_active(&seat, &root);
        if !keyboard_ok
            || !pointer_ok
            || !popup_grab_serial_allowed(
                follows_keyboard || follows_pointer,
                fresh_serial,
                client_active,
            )
        {
            tracing::debug!(
                "popup: grab refused (keyboard_ok={keyboard_ok}, \
                 pointer_ok={pointer_ok}, fresh_serial={fresh_serial}, \
                 client_active={client_active})"
            );
            grab.ungrab(PopupUngrabStrategy::All);
            return;
        }
        tracing::debug!("popup: grabbed");

        // A grab is only allowed to follow the one it was asked for, which
        // the checks above have just established for both seats.
        if let Some(keyboard) = seat.get_keyboard() {
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }

        if let Some(pointer) = seat.get_pointer() {
            // Focus kept: the pointer stays on whatever it was over, because a
            // menu grabbing focus to itself would send a leave to the window
            // that opened it and some clients close the menu on that.
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }
}

/// Whether a popup grab's serial may be honoured.
///
/// Split from the seat so the rule is testable without a display. A grab
/// that follows the seat grab already running (`follows_existing_grab`: the
/// serial names that grab, or the one before it) is a nested popup and
/// needs nothing more. Any other grab must name a recent user action and
/// come from a client the seat is already talking to
/// (`client_active`) — a fresh serial alone is only a number any client
/// can guess at, and this compositor's serials are sequential.
fn popup_grab_serial_allowed(
    follows_existing_grab: bool,
    fresh_user_serial: bool,
    client_active: bool,
) -> bool {
    follows_existing_grab || (fresh_user_serial && client_active)
}

/// Whether the seat is already talking to the client that owns `root`:
/// as the keyboard's focus, as the pointer's focus, or as either seat
/// grab's start-data focus (a popup grab's start data names its root).
///
/// That is every shape a legitimate grab arrives in — a click focuses its
/// window before the button event is delivered, a key reaches only the
/// focused client, a touch focuses what it lands on, and a nested popup's
/// parent already holds the grab — and none of the shapes a background
/// client stealing the seat arrives in.
fn popup_grab_client_active(seat: &Seat<ViewportState>, root: &WlSurface) -> bool {
    let same_client = |surface: &WlSurface| surface.id().same_client_as(&root.id());
    seat.get_keyboard()
        .and_then(|keyboard| keyboard.current_focus())
        .is_some_and(|focus| same_client(focus.surface()))
        || seat
            .get_pointer()
            .and_then(|pointer| pointer.current_focus())
            .is_some_and(|surface| same_client(&surface))
        || seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.grab_start_data())
            .and_then(|start| start.focus)
            .is_some_and(|focus| same_client(focus.surface()))
        || seat
            .get_pointer()
            .and_then(|pointer| pointer.grab_start_data())
            .and_then(|start| start.focus)
            .is_some_and(|(surface, _)| same_client(&surface))
}

/// Server-side decorations, always.
///
/// The shell draws every window frame in DOM, so a client titlebar is a
/// duplicate — and a client that draws its own frame reports a surface taller
/// than the rectangle the shell asked for, which overflows the slot rather
/// than filling it. C asks for the same thing (`src/main.c:64`, matching
/// sway).
///
/// A client is free to insist on drawing its own; the protocol allows it and
/// nothing here can stop it. Asking is all the protocol offers.
impl XdgDecorationHandler for ViewportState {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        let mode = self.decoration_mode_for(toplevel.wl_surface());
        answer_decoration(&toplevel, mode);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        // The answer does not depend on what was asked for.
        let mode = self.decoration_mode_for(toplevel.wl_surface());
        answer_decoration(&toplevel, mode);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        let mode = self.decoration_mode_for(toplevel.wl_surface());
        answer_decoration(&toplevel, mode);
    }

    fn decoration_destroyed(&mut self, toplevel: ToplevelSurface) {
        // The client dropped the decoration object, and the protocol resets
        // the mode to None with it. The policy answer does not change: the
        // shell draws the frame whether or not the object exists, and a
        // client that insists on drawing its own still may. Re-asserting
        // keeps the pending state the policy's, and the mode lands again if
        // the client creates a fresh object.
        let mode = self.decoration_mode_for(toplevel.wl_surface());
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        if crate::shell_client::initial_configure_sent(&toplevel) {
            toplevel.send_pending_configure();
        }
    }
}

fn answer_decoration(toplevel: &ToplevelSurface, mode: DecorationMode) {
    toplevel.with_pending_state(|state| {
        state.decoration_mode = Some(mode);
    });
    if crate::shell_client::initial_configure_sent(toplevel) {
        toplevel.send_configure();
    }
}

/// KDE's older server-decoration protocol, what Plasma clients spoke before
/// xdg-decoration. Smithay implements the global, so all that is left is to
/// answer with this compositor's mode and never let a client talk us into a
/// feedback loop: `request_mode` answers with what we want, not what was
/// asked for, exactly as the xdg-decoration handler does above.
impl smithay::wayland::shell::kde::decoration::KdeDecorationHandler for ViewportState {
    fn kde_decoration_state(
        &self,
    ) -> &smithay::wayland::shell::kde::decoration::KdeDecorationState {
        &self.kde_decoration_state
    }

    fn new_decoration(
        &mut self,
        surface: &WlSurface,
        decoration: &smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration,
    ) {
        answer_kde_decoration(decoration, self.decoration_mode_for(surface));
    }

    fn request_mode(
        &mut self,
        surface: &WlSurface,
        decoration: &smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration,
        _mode: smithay::reexports::wayland_server::WEnum<
            smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::Mode,
        >,
    ) {
        // The answer does not depend on what was asked for.
        answer_kde_decoration(decoration, self.decoration_mode_for(surface));
    }
}

/// The xdg and KDE enums agree numerically (Client=1, Server=2), so a single
/// conversion covers both.
fn answer_kde_decoration(
    decoration: &smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::OrgKdeKwinServerDecoration,
    mode: DecorationMode,
) {
    use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::Mode as KdeMode;
    let mode = match mode {
        DecorationMode::ServerSide => KdeMode::Server,
        _ => KdeMode::Client,
    };
    decoration.mode(mode);
}

impl ViewportState {
    fn start_xdg_drag(
        &mut self,
        surface: ToplevelSurface,
        seat_resource: wl_seat::WlSeat,
        serial: Serial,
        kind: crate::state::DragKind,
        edges: (bool, bool),
        edge: Option<&'static str>,
    ) {
        if self.locked {
            return;
        }
        let Some(seat) = Seat::<Self>::from_resource(&seat_resource) else {
            return;
        };
        // One drag at a time, as the X11 twin of this function already
        // refuses. Without this a repeated request carrying the active
        // grab's serial passed the checks below, overwrote `pointer_drag`,
        // and then installed its grab — whose installation ran the
        // replaced grab's `unset`, clearing the drag it had just been
        // handed and unsetting `Resizing` under the new grab.
        if self.pointer_drag.is_some() {
            return;
        }
        let Some(pointer) = seat.get_pointer() else {
            return;
        };
        if !pointer.has_grab(serial) {
            return;
        }
        let Some(start_data) = pointer.grab_start_data() else {
            return;
        };
        let Some((focus, _)) = start_data.focus.as_ref() else {
            return;
        };
        if !focus.id().same_client_as(&surface.wl_surface().id()) {
            return;
        }
        let Some(id) = self
            .views
            .find_by_surface(surface.wl_surface())
            .filter(|view| view.mapped && !view.minimized)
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
        if kind == crate::state::DragKind::Resize {
            surface.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Resizing);
            });
            surface.send_pending_configure();
        }
        pointer.set_grab(
            self,
            ClientDragGrab::xdg(start_data, surface, kind == crate::state::DragKind::Resize),
            serial,
            Focus::Clear,
        );
    }

    /// Server side unless the config file says `"decorations": "client"` —
    /// or a matching rule says otherwise for this window, Hyprland's
    /// `decorate` effect, which overrides the global either way.
    fn decoration_mode_for(&self, surface: &WlSurface) -> DecorationMode {
        let server = self
            .views
            .find_by_surface(surface)
            .and_then(|view| {
                view.rule_decorate.or_else(|| {
                    crate::config::rule_flag(
                        self.config.rules.as_ref(),
                        "decorate",
                        &view.app_id(),
                        &view.title(),
                        view.tag.as_deref(),
                    )
                })
            })
            .unwrap_or(self.server_decorations);
        if server {
            DecorationMode::ServerSide
        } else {
            DecorationMode::ClientSide
        }
    }

    /// Re-answer the decoration question for one window, for when a rule
    /// starts or stops matching it. The client is told the same thing a
    /// fresh `new_decoration` would answer, at the moment the rule moved.
    pub(crate) fn refresh_decoration(&mut self, id: u32) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let Some(toplevel) = view.window.toplevel() else {
            return;
        };
        let mode = self.decoration_mode_for(toplevel.wl_surface());
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        if crate::shell_client::initial_configure_sent(toplevel) {
            toplevel.send_pending_configure();
        }
    }

    /// Tell the shell who this window belongs to now.
    ///
    /// Nothing before it is mapped: the shell has not been told the window
    /// exists, so a message about its parent names an id it has never seen.
    /// `view.added` carries the parent for everything announced after this
    /// point, which is what makes the two paths cover the whole of it.
    pub(crate) fn notify_parent(&mut self, surface: &WlSurface) {
        let Some(view) = self.views.find_by_surface(surface) else {
            return;
        };
        if !view.mapped {
            return;
        }
        let id = view.id;
        let parent = self.views.parent_id_of(view);
        // The taskbar's list carries it too: a window that is claimed by
        // another one after it mapped — an xdg-foreign import is how a
        // portal's chooser gets there — is listed as its own program until it
        // is told.
        self.foreign_management_state.set_parent(id, parent);
        self.notify(&Event::ViewParent { id, parent });
    }

    pub(crate) fn notify_props(&mut self, surface: &WlSurface) {
        let Some(view) = self.views.find_by_surface(surface) else {
            return;
        };
        // Before the window is announced there is nothing to update.
        if !view.mapped {
            return;
        }
        let (title, app_id) = (view.title(), view.app_id());
        // The outside list carries the same change; a taskbar showing a stale
        // title is the same bug as a dock showing one.
        if let Some(foreign) = view.foreign.as_ref() {
            foreign.send_title(&title);
            foreign.send_app_id(&app_id);
            foreign.send_done();
        }
        let id = view.id;
        self.foreign_management_state.update(id, &title, &app_id);
        let icon = view.icon.clone();
        let tag = view.tag.clone();
        // Read here, before the mutable borrow below: the content type walks
        // the surface tree, which needs the view.
        let content = view.content_type().to_owned();
        // Whether an explicit `view.capture` has already answered for this
        // window. Read before the mutable borrow below. A re-derived denial
        // only applies until the shell — or a `viewport msg -t view.capture` —
        // has said what the policy really is; otherwise a title Chromium
        // changes while loading keeps undoing a permission that was granted.
        let capture_resolved = view.capture_resolved;
        let capture_allowed = crate::config::initially_allows_capture(
            self.config.rules.as_ref(),
            &app_id,
            &title,
            tag.as_deref(),
        );
        if !capture_resolved && !capture_allowed {
            if let Some(view) = self.views.get_mut(id) {
                view.capture_allowed = false;
            }
        }
        let event = Event::ViewProps {
            id,
            title,
            app_id,
            tag,
            icon,
            content,
        };
        self.notify(&event);
    }

    /// Tell the shell if a window's `wp_content_type_v1` changed.
    ///
    /// The type is not a request and does not come through `notify_props`'s
    /// other callers: it changes on a commit, so a window that starts playing
    /// a video is noticed here. The whole props event is sent, which is what
    /// makes the shell re-run its rules and resolve a `content` matcher.
    ///
    /// The commit can be a surface inside the window rather than the window
    /// itself — the type is declared on the surface that paints, and a
    /// desynced subsurface commits without its parent — so the surface is
    /// resolved to the tree it belongs to before the view is looked up. Keyed
    /// on the surface that committed, a declaration made inside the window
    /// reached no view at all, and the cached value the frame path reads would
    /// have gone stale against the walk above it.
    pub(crate) fn notify_content_change(&mut self, surface: &WlSurface) {
        // `get_parent` unwraps a destroyed surface's removed private data, so
        // a surface that is already gone cannot be resolved to its tree.
        if !surface.is_alive() {
            return;
        }
        let root = crate::handlers::compositor::owning_root_surface(surface);
        let Some(view) = self.views.find_by_surface(&root) else {
            return;
        };
        let content = view.content_type();
        if view.content == content {
            return;
        }
        let id = view.id;
        if let Some(view) = self.views.get_mut(id) {
            view.content = content.to_owned();
        }
        self.notify_props(&root);
    }

    /// Set the state a client asked for and tell the shell.
    fn answer_fullscreen(
        &mut self,
        surface: &ToplevelSurface,
        fullscreen: bool,
        output: Option<&smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
    ) {
        crate::apply::set_toplevel_state(surface, xdg_toplevel::State::Fullscreen, fullscreen);
        let mut fullscreen_size = None;
        if fullscreen {
            if let Some(view) = self.views.find_by_surface(surface.wl_surface()) {
                if let Some(geometry) =
                    crate::apply::fullscreen_output_geometry(self, &view.window, output)
                {
                    let (w, h) = crate::apply::configure_size(
                        (geometry.size.w, geometry.size.h),
                        view.min_size(),
                    );
                    surface.with_pending_state(|pending| {
                        pending.size = Some((w, h).into());
                    });
                    fullscreen_size = Some((view.id, w, h));
                }
            }
        }
        if crate::shell_client::initial_configure_sent(surface) {
            surface.send_configure();
        }
        if let Some((id, w, h)) = fullscreen_size {
            self.sync_configured_size(id, w, h);
        }

        let Some(view) = self.views.find_by_surface(surface.wl_surface()) else {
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
        // Only once the shell knows the window exists.
        //
        // A client is allowed to ask for fullscreen before its first commit —
        // mpv --fullscreen and most games do — and that is well before the
        // window is announced. The command went out anyway, naming a view the
        // shell had never heard of, so it was dropped; then `view.added`
        // arrived carrying no fullscreen state and the window opened in a
        // frame. The announce path re-sends this once there is something to
        // send it about.
        if mapped {
            self.notify_fullscreen(id, fullscreen);
        }
    }

    fn answer_maximized(&mut self, surface: &ToplevelSurface, maximized: bool) {
        crate::apply::set_toplevel_state(surface, xdg_toplevel::State::Maximized, maximized);
        if crate::shell_client::initial_configure_sent(surface) {
            surface.send_configure();
        }

        let Some(view) = self.views.find_by_surface(surface.wl_surface()) else {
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

    /// Tell the shell a window's fullscreen state.
    ///
    /// The layout is the shell's, so this is the whole of what the compositor
    /// does about fullscreen — the rectangle comes back as an ordinary
    /// `view.layout`. Shared by the xdg and X11 paths so both windows mean the
    /// same thing by it.
    pub(crate) fn notify_fullscreen(&mut self, id: u32, fullscreen: bool) {
        self.notify(&super::window_state_command("fullscreen", id, fullscreen));
        // Whether a screen should be in HDR is a question about which windows
        // are fullscreen, and that just changed. Answered on the loop turn.
        self.auto_hdr_pending = true;
    }

    pub(crate) fn notify_maximized(&mut self, id: u32, maximized: bool) {
        self.notify(&super::window_state_command("maximized", id, maximized));
    }

    pub(crate) fn notify_minimized(&mut self, id: u32, minimized: bool) {
        self.notify(&super::window_state_command("minimized", id, minimized));
    }

    /// Constrain a popup against the screen its parent is on.
    ///
    /// `pub(crate)`: a layer surface's popups go through the same resolver,
    /// and `WlrLayerShellHandler::new_popup` lives in `layer_shell.rs`.
    pub(crate) fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        // The output the popup is constrained against, the rectangle that
        // says where the root's screen ends, and the offset the positioner's
        // target is stated from.
        //
        // A toplevel's popup is constrained against the rectangle of the
        // window the toplevel belongs to, on the output holding most of that
        // window: the positioner slides a menu until it fits the rectangle it
        // is given, so handing it the first output's rectangle while the
        // window sits on the second described a screen ending thousands of
        // pixels to the left, and the menu was pushed off the left edge to
        // "fit" — configured at -320,32 and invisible, which is a menu that
        // does not open. By area rather than by first-touch, because a client
        // with client-side decorations draws shadows outside its window and a
        // shadow's overlap named the wrong screen.
        //
        // A layer surface's popup — a bar's tray menu, a launcher's
        // completion list — has no view: its root is the layer surface
        // itself, and its rectangle comes from the layer map, found through
        // the owner `get_popup` recorded. There is no window offset to take
        // off: the root sits where the layer sits, at the layer's rectangle
        // moved onto the layout.
        let (_output, target) = if let Some(view) = self.views.find_by_surface(&root) {
            let Some(window_rect) = self.space.element_geometry(&view.window) else {
                return;
            };
            let Some(output) = self.space.outputs().max_by_key(|output| {
                self.space
                    .output_geometry(output)
                    .and_then(|geometry| geometry.intersection(window_rect))
                    .map(|shared| shared.size.w as i64 * shared.size.h as i64)
                    .unwrap_or(0)
            }) else {
                return;
            };
            let Some(output_geo) = self.space.output_geometry(output) else {
                return;
            };
            // The positioner's target is relative to the parent's geometry,
            // which is the window's own origin within its surface.
            let parent_offset = get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
            (
                output.clone(),
                popup_target(output_geo, parent_offset, window_rect.loc),
            )
        } else if let Some((output, layer)) = crate::layer::owner(&root) {
            // Borrowed for the geometry lookups, moved for the target only
            // after the borrows end: `layer_map_for_output` takes the output
            // by reference and the tuple owns it.
            let geometry = {
                let map = smithay::desktop::layer_map_for_output(&output);
                map.layer_geometry(&layer)
            };
            let Some(layer_geo) = geometry else {
                return;
            };
            let Some(output_geo) = self.space.output_geometry(&output) else {
                return;
            };
            let parent_offset = get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
            (
                output,
                layer_popup_target(output_geo, layer_geo, parent_offset),
            )
        } else {
            return;
        };

        popup.with_pending_state(|state| {
            let asked = state.positioner.get_geometry();
            state.geometry = state.positioner.get_unconstrained_geometry(target);
            // Everything the placement is decided from, because "the menu is
            // in the wrong place" has three possible authors: the client's
            // positioner, the rectangle handed to it, or the sliding done to
            // fit.
            tracing::debug!(
                "popup: anchor {:?} {:?} gravity {:?} asked {},{} {}x{} \
                 in target {},{} {}x{} becomes {},{}",
                state.positioner.anchor_rect,
                state.positioner.anchor_edges,
                state.positioner.gravity,
                asked.loc.x,
                asked.loc.y,
                asked.size.w,
                asked.size.h,
                target.loc.x,
                target.loc.y,
                target.size.w,
                target.size.h,
                state.geometry.loc.x,
                state.geometry.loc.y,
            );
        });
    }
}

/// Translate an output rectangle into the parent surface's coordinate space.
///
/// Both origins are untrusted: the shell controls where `Space` maps the
/// window, and a client controls the popup's offset inside its toplevel. The
/// subtraction is done wide so either can be at a coordinate limit without
/// aborting the compositor; a rectangle driven off the edge of the world
/// clamps there, which is the same non-answer the positioner already handles.
fn popup_target(
    output: Rectangle<i32, Logical>,
    parent_offset: Point<i32, Logical>,
    window_offset: Point<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let x = i64::from(output.loc.x) - i64::from(parent_offset.x) - i64::from(window_offset.x);
    let y = i64::from(output.loc.y) - i64::from(parent_offset.y) - i64::from(window_offset.y);
    let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Rectangle::new((clamp(x), clamp(y)).into(), output.size)
}

fn xdg_resize_edges(edges: xdg_toplevel::ResizeEdge) -> Option<(&'static str, (bool, bool))> {
    use xdg_toplevel::ResizeEdge;

    match edges {
        ResizeEdge::Top => Some(("top", (false, true))),
        ResizeEdge::TopLeft => Some(("top-left", (true, true))),
        ResizeEdge::TopRight => Some(("top-right", (false, true))),
        ResizeEdge::Bottom => Some(("bottom", (false, false))),
        ResizeEdge::BottomLeft => Some(("bottom-left", (true, false))),
        ResizeEdge::BottomRight => Some(("bottom-right", (false, false))),
        ResizeEdge::Left => Some(("left", (true, false))),
        ResizeEdge::Right => Some(("right", (false, false))),
        _ => None,
    }
}

pub(crate) struct ClientDragGrab {
    start_data: PointerGrabStartData<ViewportState>,
    /// Only xdg-shell has a protocol resizing state to clear when the grab ends.
    resize_surface: Option<ToplevelSurface>,
}

impl ClientDragGrab {
    fn xdg(
        start_data: PointerGrabStartData<ViewportState>,
        surface: ToplevelSurface,
        resizing: bool,
    ) -> Self {
        Self {
            start_data,
            resize_surface: resizing.then_some(surface),
        }
    }

    pub(crate) fn x11(start_data: PointerGrabStartData<ViewportState>) -> Self {
        Self {
            start_data,
            resize_surface: None,
        }
    }
}

impl PointerGrab<ViewportState> for ClientDragGrab {
    fn motion(
        &mut self,
        data: &mut ViewportState,
        handle: &mut PointerInnerHandle<'_, ViewportState>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
    }

    fn relative_motion(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        _event: &RelativeMotionEvent,
    ) {
    }

    fn button(
        &mut self,
        data: &mut ViewportState,
        handle: &mut PointerInnerHandle<'_, ViewportState>,
        event: &ButtonEvent,
    ) {
        if event.state == ButtonState::Released && event.button == self.start_data.button {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _details: AxisFrame,
    ) {
    }

    fn frame(
        &mut self,
        data: &mut ViewportState,
        handle: &mut PointerInnerHandle<'_, ViewportState>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GestureSwipeBeginEvent,
    ) {
    }

    fn gesture_swipe_update(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GestureSwipeUpdateEvent,
    ) {
    }

    fn gesture_swipe_end(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GestureSwipeEndEvent,
    ) {
    }

    fn gesture_pinch_begin(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GesturePinchBeginEvent,
    ) {
    }

    fn gesture_pinch_update(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GesturePinchUpdateEvent,
    ) {
    }

    fn gesture_pinch_end(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GesturePinchEndEvent,
    ) {
    }

    fn gesture_hold_begin(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GestureHoldBeginEvent,
    ) {
    }

    fn gesture_hold_end(
        &mut self,
        _data: &mut ViewportState,
        _handle: &mut PointerInnerHandle<'_, ViewportState>,
        _event: &GestureHoldEndEvent,
    ) {
    }

    fn start_data(&self) -> &PointerGrabStartData<ViewportState> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut ViewportState) {
        data.finish_pointer_drag();
        if let Some(surface) = self.resize_surface.as_ref() {
            // The client can be gone by the time Smithay discards the grab,
            // and it discards it precisely because the focus surface died. A
            // pending state on a destroyed surface has no data to touch.
            if !smithay::utils::IsAlive::alive(surface.wl_surface()) {
                return;
            }
            surface.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Resizing);
            });
            surface.send_pending_configure();
        }
    }
}

/// Send the initial configure a client is waiting on before it will paint.
pub fn handle_commit(state: &mut ViewportState, surface: &WlSurface, skip_initial_configure: bool) {
    if !skip_initial_configure {
        if let Some(view) = state.views.find_by_surface(surface) {
            if let Some(toplevel) = view.window.toplevel() {
                let sent = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        // Read, not obeyed: a panic in whichever thread held this
                        // last says nothing about the configure, and this runs on
                        // every commit — a poisoned lock here would leave a client
                        // unpainted, not hand anybody a diagnosis. The same
                        // pattern `render_frame` uses for the same kind of lock.
                        .map(|data| {
                            data.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .initial_configure_sent
                        })
                        .unwrap_or(true)
                });
                if !sent {
                    let mode = state.decoration_mode_for(surface);
                    toplevel.with_pending_state(|pending| {
                        pending.decoration_mode = Some(mode);
                    });
                    toplevel.send_configure();
                }
            }
        }
    }

    state.popups.commit(surface);
    if let Some(popup) = state.popups.find_popup(surface) {
        match popup {
            PopupKind::Xdg(ref xdg) => {
                if !xdg.is_initial_configure_sent() {
                    // The initial configure is always allowed, so this cannot
                    // legitimately fail — but a client racing us here must
                    // not take the whole session down with it.
                    if let Err(e) = xdg.send_configure() {
                        tracing::warn!("could not send a popup its initial configure: {e}");
                        return;
                    }
                    let geometry = xdg.with_pending_state(|state| state.geometry);
                    tracing::debug!(
                        "popup: configured at {},{} {}x{}",
                        geometry.loc.x,
                        geometry.loc.y,
                        geometry.size.w,
                        geometry.size.h
                    );
                }
            }
            PopupKind::InputMethod(_) => {}
        }
    }
}

/// Target rectangle for a popup anchored to a layer surface on `output_geo`.
///
/// `layer_geo` is output-local (as `LayerMap::layer_geometry` returns it), so
/// the layer's global origin is `output_geo.loc + layer_geo.loc`.
fn layer_popup_target(
    output_geo: Rectangle<i32, Logical>,
    layer_geo: Rectangle<i32, Logical>,
    parent_offset: Point<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let layer_origin = Point::from((
        output_geo.loc.x.saturating_add(layer_geo.loc.x),
        output_geo.loc.y.saturating_add(layer_geo.loc.y),
    ));
    popup_target(output_geo, parent_offset, layer_origin)
}

#[cfg(test)]
mod layer_popup_tests {
    use super::*;

    /// A layer surface's popup is unconstrained against the layer's own
    /// rectangle, and the target is stated from the layer's screen position.
    ///
    /// The computation needs a live layer map and a committed layer surface,
    /// so the two halves this can decide without one are the arithmetic —
    /// `popup_target` with a zero window offset is the layer case — and the
    /// positioner's answer for a menu that overhangs the edge it is anchored
    /// to. That is the reported fault: a tray menu anchored at x=1850 on a
    /// 1920 screen was left hanging off the edge rather than slid back in.
    #[test]
    fn a_popup_hanging_off_the_right_edge_is_slid_back_in() {
        use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_positioner as xdg;
        use smithay::wayland::shell::xdg::PositionerState;

        // A top bar the width of the screen: the menu is anchored to its
        // tray icon near the right edge.
        let bar = Rectangle::new((0, 0).into(), (1920, 32).into());
        // No window offset: the layer root sits where the layer sits. The
        // popup's parent (the bar) is at the layout's origin, so the parent
        // offset is zero too.
        let target = popup_target(bar, Point::from((0, 0)), Point::from((0, 0)));

        let positioner = PositionerState {
            anchor_rect: Rectangle::new((1850, 32).into(), (20, 20).into()),
            anchor_edges: xdg::Anchor::BottomRight,
            gravity: xdg::Gravity::BottomRight,
            // The adjustments are what a client that wants to be usable asks
            // for: slide in either axis.
            constraint_adjustment: xdg::ConstraintAdjustment::SlideX
                | xdg::ConstraintAdjustment::SlideY,
            rect_size: (300, 200).into(),
            ..Default::default()
        };
        let asked = positioner.get_geometry();
        assert!(
            asked.loc.x + asked.size.w > 1920,
            "the asked-for geometry hangs off the screen: {asked:?}"
        );

        let unconstrained = positioner.get_unconstrained_geometry(target);
        assert!(
            unconstrained.loc.x >= 0 && unconstrained.loc.x + unconstrained.size.w <= 1920,
            "slid back inside the output, not clipped at the edge: {unconstrained:?}"
        );
    }

    /// And the same target arithmetic through the window path, which is the
    /// shape the xdg case already took: the output's origin, less the
    /// parent's offset, less the window's own.
    #[test]
    fn the_target_arithmetic_is_the_one_the_positioner_takes() {
        let output = Rectangle::new((1920, 0).into(), (1920, 1080).into());
        let target = popup_target(output, Point::from((10, 5)), Point::from((1950, 20)));
        assert_eq!(target.loc, (-40, -25).into());
        assert_eq!(target.size, output.size, "the size is the screen's");
    }

    /// Both hooks reach the unconstrainer: the xdg path did; the layer path
    /// did not, and a layer-anchored menu was the one case nothing ever
    /// slid back.
    #[test]
    fn layer_popup_target_uses_layer_and_output_origins() {
        // Secondary monitor at x = 1920 with a top bar at (0, 0): the popup's
        // target starts at (0, 0), not (1920, 0).
        let secondary = Rectangle::<i32, Logical>::new((1920, 0).into(), (1920, 1080).into());
        let top_bar = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 32).into());
        let target = layer_popup_target(secondary, top_bar, (0, 0).into());
        assert_eq!(target.loc, (0, 0).into());
        assert_eq!(target.size, secondary.size);

        // Bottom bar at y = 1048 on a 1920x1080 monitor: the output runs from
        // y = -1048 to y = 32 in the bar's coordinates, so upward menus fit and
        // downward menus slide back onto the screen.
        let primary = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 1080).into());
        let bottom_bar = Rectangle::<i32, Logical>::new((0, 1048).into(), (1920, 32).into());
        let target = layer_popup_target(primary, bottom_bar, (0, 0).into());
        assert_eq!(target.loc, (0, -1048).into());
        assert_eq!(target.size, primary.size);
    }

    #[test]
    fn both_popup_hooks_unconstrain() {
        let xdg = include_str!("xdg_shell.rs");
        let xdg = xdg.split("#[cfg(test)]").next().unwrap_or(xdg);
        let start = xdg.find("fn new_popup(").expect("the xdg new_popup hook");
        let body = &xdg[start
            ..start
                + xdg[start..]
                    .find("fn reposition_request(")
                    .expect("the end of the xdg hook")];
        assert!(
            body.contains("self.unconstrain_popup(&surface)"),
            "an xdg popup is unconstrained when it arrives"
        );

        let layer = include_str!("layer_shell.rs");
        let layer = layer.split("#[cfg(test)]").next().unwrap_or(layer);
        let start = layer
            .find("fn new_popup(")
            .expect("the layer new_popup hook");
        // The hook is the last member of the trait impl; the body runs to the
        // impl's closing brace, which is the one followed by a blank line and
        // the state impl below.
        let end = layer
            .find("impl ViewportState {")
            .expect("the state impl that follows the hook");
        let body = &layer[start..end];
        assert!(
            body.contains("self.unconstrain_popup(&surface)"),
            "a layer popup must be unconstrained when it arrives too"
        );
        // And the resolver knows the layer case: the owner lookup lives in
        // the xdg file, where the resolver is.
        assert!(
            xdg.contains("crate::layer::owner(&root)"),
            "the unconstrainer must find a layer root's rectangle through its owner"
        );
    }
}

#[cfg(test)]
mod drag_tests {
    use super::*;

    /// A popup grab from nowhere — no grab to follow, no fresh user-action
    /// serial, no seat focus belonging to its client — is the background
    /// client stealing the keyboard and pointer with a guessed serial, and
    /// it is refused. A fresh serial alone does not save it either: the
    /// serials are sequential, so the number is guessable and only the
    /// already-focused client may spend it. A grab following the running
    /// grab (a nested popup) needs neither.
    #[test]
    fn a_popup_grab_needs_a_followed_grab_or_a_fresh_serial_from_the_focused_client() {
        assert!(!popup_grab_serial_allowed(false, false, false));
        assert!(!popup_grab_serial_allowed(false, true, false));
        assert!(!popup_grab_serial_allowed(false, false, true));
        assert!(popup_grab_serial_allowed(false, true, true));
        assert!(popup_grab_serial_allowed(true, false, false));
    }

    #[test]
    fn xdg_resize_edges_preserve_corner_direction() {
        use xdg_toplevel::ResizeEdge::*;

        assert_eq!(xdg_resize_edges(TopLeft), Some(("top-left", (true, true))));
        assert_eq!(
            xdg_resize_edges(TopRight),
            Some(("top-right", (false, true)))
        );
        assert_eq!(
            xdg_resize_edges(BottomLeft),
            Some(("bottom-left", (true, false)))
        );
        assert_eq!(
            xdg_resize_edges(BottomRight),
            Some(("bottom-right", (false, false)))
        );
        assert_eq!(xdg_resize_edges(Top), Some(("top", (false, true))));
        assert_eq!(xdg_resize_edges(Left), Some(("left", (true, false))));
        assert_eq!(xdg_resize_edges(None), std::option::Option::None);
    }

    /// The popup target translation must survive coordinate limits on either
    /// side: the shell places windows, and clients place popups.
    #[test]
    fn popup_target_saturates_extreme_origins() {
        let output = Rectangle::<i32, Logical>::new((0, 0).into(), (100, 50).into());
        let target = popup_target(output, (i32::MIN, i32::MIN).into(), (0, 0).into());
        assert_eq!(target.loc, (i32::MAX, i32::MAX).into());
        assert_eq!(target.size, output.size);

        let target = popup_target(output, (0, 0).into(), (i32::MIN, i32::MAX).into());
        assert_eq!(target.loc, (i32::MAX, -i32::MAX).into());

        let target = popup_target(
            Rectangle::<i32, Logical>::new((i32::MIN, i32::MIN).into(), (1, 1).into()),
            (1, 1).into(),
            (0, 0).into(),
        );
        assert_eq!(target.loc, (i32::MIN, i32::MIN).into());
    }

    /// `no_auto_hdr` matches on title, app id and tag, so each setter has to
    /// arm the re-decision: a game that retitles itself while fullscreen must
    /// be released — or claimed — without waiting for an unrelated window
    /// event. Pinned on the source, because driving the three setters here
    /// needs a live client on each protocol.
    #[test]
    fn a_title_app_id_or_tag_change_arms_the_auto_hdr_decision() {
        let xdg = include_str!("xdg_shell.rs");
        let xdg = xdg.split("#[cfg(test)]").next().unwrap_or(xdg);
        for hook in ["fn title_changed(", "fn app_id_changed("] {
            let start = xdg.find(hook).expect("the xdg hook");
            let body = &xdg[start..start + 600];
            assert!(
                body.contains("self.auto_hdr_pending = true;"),
                "{hook} must arm the auto-HDR re-decision"
            );
        }
        let tags = include_str!("mod.rs");
        let tags = tags.split("#[cfg(test)]").next().unwrap_or(tags);
        let start = tags.find("fn set_tag(").expect("the set_tag hook");
        let body = &tags[start..start + 900];
        assert!(
            body.contains("self.auto_hdr_pending = true;"),
            "set_tag must arm the auto-HDR re-decision"
        );
    }

    #[test]
    fn start_xdg_drag_refuses_while_locked() {
        use crate::handlers::test_client::Harness;

        let mut h = Harness::new("xdg-drag-locked");
        let (id, _surface, _xdg_surface, toplevel, _buf) = h.create_and_map(400, 300, "drag");
        h.layout(id, 400, 300, false);
        h.pump();

        let seat = h.client.seat.clone().expect("client seat");
        h.state.inject_pointer(100.0, 100.0);
        h.pump();
        h.state.inject_button(0x110, true);
        h.pump();

        let serial = h
            .state
            .user_action_serials
            .last()
            .expect("button press serial")
            .0;

        h.state.locked = true;
        toplevel._move(&seat, serial.into());
        h.pump();
        assert!(
            h.state.pointer_drag.is_none(),
            "start_xdg_drag must refuse to start a move drag while locked"
        );

        h.state.locked = false;
        toplevel._move(&seat, serial.into());
        h.pump();
        assert!(
            h.state.pointer_drag.is_some(),
            "the same valid grab serial starts a move drag once unlocked"
        );
    }
}
