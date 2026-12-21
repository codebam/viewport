// SPDX-License-Identifier: GPL-3.0-or-later
//
// Smithay protocol handler implementations.
//
// Adapted from smithay's `smallvil` example, which is MIT-licensed; this crate
// is GPL-3.0-or-later, which MIT permits.

mod capture;
pub(crate) mod compositor;
pub(crate) mod dmabuf;
mod drm_lease;
mod pointer;
pub(crate) mod selection;
mod xdg_shell;

pub mod layer_shell;
pub mod session_lock;
pub mod xwayland;

use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::output::OutputHandler;
use smithay::wayland::selection::data_device::set_data_device_focus;
use smithay::wayland::selection::primary_selection::set_primary_focus;

use crate::state::ViewportState;

impl SeatHandler for ViewportState {
    // Not `WlSurface`: an X11 window has to be focused through the X server as
    // well, and smithay only does that for a focus that *is* an `X11Surface`.
    // See `keyboard_focus.rs`.
    type KeyboardFocus = crate::keyboard_focus::KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    /// A client set its own pointer image, or asked for a named one.
    ///
    /// Kept rather than acted on: what is drawn is decided at render time,
    /// because the same status has to produce a different image on an output
    /// with a different scale.
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        self.cursor_status = image;
        // The pointer changing shape is a visible change with no other reason
        // to draw a frame behind it.
        self.needs_render = true;
    }

    fn focus_changed(
        &mut self,
        seat: &Seat<Self>,
        focused: Option<&crate::keyboard_focus::KeyboardFocus>,
    ) {
        let dh = &self.display_handle;
        let client = focused.and_then(|focus| dh.get_client(focus.surface().id()).ok());
        // Clipboard and middle-click primary selection follow the same focus.
        // Smithay offers the current selection to a client only when it is
        // told the focus moved, so setting just the data-device focus left
        // every client with no primary-selection offer to paste from.
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
        // Catches a text-input that was already enabled on the surface
        // gaining focus — `commit` alone would only notice the next time that
        // client paints, which for a window that was merely clicked into and
        // not typed into yet might be a while. See `sync_osk_wanted`'s own
        // doc comment in `input.rs` for the rest of when this runs.
        self.sync_osk_wanted();
    }
}

/// Tablet tools, which cursor-shape requires whether or not there is a tablet.
///
/// A tool can name its own cursor exactly as a pointer can, so the protocol's
/// dispatch asks for this. The focus type is the same surface every other input
/// uses, which is right — a pen points at a window like anything else.
///
/// The image is kept apart from the pointer's. They are two devices sharing one
/// visible cursor, and a drawing application setting a crosshair for the pen
/// has said nothing about what the mouse should be; folding them into one
/// status would let each overwrite the other's choice. `cursor_for` decides
/// which is showing, and the pen wins while it is in proximity because it is
/// the device being used.
impl smithay::input::tablet::TabletSeatHandler for ViewportState {
    type ToolFocus = WlSurface;

    fn tablet_tool_image(
        &mut self,
        _tool: &smithay::backend::input::TabletToolDescriptor,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        // Not filtered by which tool: there is one cursor on screen, and the
        // last tool to say something is the one being drawn with.
        self.tablet_cursor_status = Some(image);
        // Same reason the pointer's own callback does it — the picture
        // changing is a visible change with nothing else to prompt a frame.
        self.needs_render = true;
    }
}

impl OutputHandler for ViewportState {
    /// A client bound a `wl_output` after its foreign-toplevel handles
    /// already exist.
    ///
    /// Publication and every move announce through
    /// `Output::client_outputs(client)`, which is empty for a client that
    /// has not bound the output yet — so the handle never got its
    /// `output_enter`, and a later move would send `output_leave` with no
    /// enter behind it. Smithay calls this after the geometry, modes and
    /// (for version 4) name and description have gone out on the new
    /// `wl_output`, and the instance is already in the output's list —
    /// which is why the re-announce can name it directly.
    fn output_bound(
        &mut self,
        output: smithay::output::Output,
        wl_output: smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) {
        self.foreign_management_state
            .announce_outputs_for(&output, &wl_output);
    }
}

/// An input method's own surfaces: the candidate list a Japanese or Chinese
/// method draws while a word is being composed.
///
/// They are popups, tracked in the same manager as an application's menus,
/// which is what puts them on screen — `Window::render_elements` draws the
/// popups belonging to a surface along with it.
impl smithay::wayland::input_method::InputMethodHandler for ViewportState {
    fn new_popup(&mut self, surface: smithay::wayland::input_method::PopupSurface) {
        if let Err(e) = self
            .popups
            .track_popup(smithay::desktop::PopupKind::from(surface))
        {
            tracing::warn!("could not track an input method popup: {e}");
        }
    }

    fn popup_repositioned(&mut self, _surface: smithay::wayland::input_method::PopupSurface) {
        self.needs_render = true;
        let _ = self.refresh_pointer_focus();
    }

    fn dismiss_popup(&mut self, surface: smithay::wayland::input_method::PopupSurface) {
        let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) else {
            return;
        };
        let dismissed = smithay::desktop::PopupManager::dismiss_popup(
            &parent,
            &smithay::desktop::PopupKind::from(surface),
        );
        if dismissed.is_ok() {
            self.needs_render = true;
            let _ = self.refresh_pointer_focus();
        }
    }

    /// Where the text being composed is, so the candidate list can sit under
    /// it rather than at the corner of the screen.
    fn parent_geometry(
        &self,
        parent: &WlSurface,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
        use smithay::wayland::seat::WaylandFocus as _;
        self.space
            .elements()
            .find_map(|window| {
                (window.wl_surface().as_deref() == Some(parent)).then(|| window.geometry())
            })
            .unwrap_or_default()
    }
}

/// A client asking to be given the compositor's own chords.
///
/// Granted on the spot, and only ever while that surface has the keyboard:
/// the inhibitor is per surface, so a virtual machine takes Mod4 while it is
/// focused and gives it back the moment focus leaves. Asking the user first is
/// what a compositor with a notification and a policy would do, and there is
/// no policy here to ask about — refusing outright would mean no VM or remote
/// desktop can ever be driven from inside.
impl smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitHandler
    for ViewportState
{
    fn keyboard_shortcuts_inhibit_state(
        &mut self,
    ) -> &mut smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(
        &mut self,
        inhibitor: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor,
    ) {
        use smithay::utils::IsAlive as _;

        // Dead ones first: a client that went away leaves its inhibitor
        // behind, and the list is walked on every key press.
        self.shortcut_inhibitors
            .retain(|existing| existing.wl_surface().alive());
        inhibitor.activate();
        self.shortcut_inhibitors.push(inhibitor);
    }

    fn inhibitor_destroyed(
        &mut self,
        inhibitor: smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor,
    ) {
        // Smithay has already removed it from its own list; without doing the
        // same here the entry survives until the next `new_inhibitor` prunes
        // the list. A held inhibitor owns its `WlSurface`, and through the
        // surface's last committed buffer an shm client's whole pool stays
        // mapped for as long as the entry does.
        self.shortcut_inhibitors.retain(|held| held != &inhibitor);
    }
}

/// The shell command announcing a window-state change: `window.<state>.set`
/// with the view id and the new value as `0`/`1`.
///
/// Centralized so the xdg notify helpers and the foreign-toplevel requests
/// below put the same bytes on the wire for the same state change.
pub(crate) fn window_state_command(state: &'static str, id: u32, on: bool) -> viewport_ipc::Event {
    viewport_ipc::Event::ShellCommand {
        command: format!("window.{state}.set"),
        args: vec![id.to_string(), u8::from(on).to_string()],
    }
}

/// Acting on the window list from outside: `rofi -show window`, wlrctl, a
/// taskbar with a click-to-focus list.
impl crate::foreign_toplevel::ForeignToplevelHandler for ViewportState {
    fn foreign_toplevel_state(&mut self) -> &mut crate::foreign_toplevel::ForeignToplevelState {
        &mut self.foreign_management_state
    }

    fn activate_toplevel(&mut self, id: u32) {
        // A locked session is not taking requests to move the keyboard. The
        // same rule as the activation token below, and for the same reason:
        // the next thing typed at a lock screen is a password.
        if self.locked {
            tracing::debug!("ignoring foreign-toplevel activation {id} while locked");
            return;
        }
        // Only a window that is actually on screen:
        // focusing one the shell has parked on another workspace, or hidden,
        // would move the keyboard somewhere the user cannot see.
        if self
            .views
            .get(id)
            .is_some_and(|view| view.mapped && view.visible)
        {
            crate::apply::focus_view(self, id);
        }
    }

    fn close_toplevel(&mut self, id: u32) {
        if self.locked {
            tracing::debug!("ignoring foreign-toplevel close {id} while locked");
            return;
        }
        if let Some(view) = self.views.get(id) {
            view.request_close();
        }
    }

    fn fullscreen_toplevel(&mut self, id: u32, fullscreen: bool) {
        if self.locked {
            tracing::debug!("ignoring foreign-toplevel fullscreen {id} while locked");
            return;
        }
        // Apply the client state here: the shell command below suppresses its
        // echo because the request normally came from that client. A foreign
        // requester is different and otherwise changed only the DOM frame.
        if !crate::apply::set_view_fullscreen(self, id, fullscreen) {
            return;
        }
        self.notify(&window_state_command("fullscreen", id, fullscreen));
    }

    fn maximize_toplevel(&mut self, id: u32, maximized: bool) {
        if self.locked {
            tracing::debug!("ignoring foreign-toplevel maximize {id} while locked");
            return;
        }
        if !crate::apply::set_view_maximized(self, id, maximized) {
            return;
        }
        self.notify(&window_state_command("maximized", id, maximized));
    }

    fn minimize_toplevel(&mut self, id: u32, minimized: bool) {
        if self.locked {
            tracing::debug!("ignoring foreign-toplevel minimize {id} while locked");
            return;
        }
        if !crate::apply::set_view_minimized(self, id, minimized) {
            return;
        }
        self.notify(&window_state_command("minimized", id, minimized));
    }
}

impl crate::tearing::TearingControlHandler for ViewportState {
    fn tearing_control_state(&mut self) -> &mut crate::tearing::TearingControlState {
        &mut self.tearing_state
    }
}

impl crate::output_power::OutputPowerHandler for ViewportState {
    fn output_power_state(&mut self) -> &mut crate::output_power::OutputPowerState {
        &mut self.output_power_state
    }

    fn set_output_power(&mut self, output: &smithay::output::Output, on: bool) {
        if self.locked {
            return;
        }
        ViewportState::set_output_power(self, output, on);
    }

    fn output_power(&mut self, output: &smithay::output::Output) -> bool {
        self.output_powered(output)
    }
}

impl crate::gamma::GammaControlHandler for ViewportState {
    fn gamma_control_state(&mut self) -> &mut crate::gamma::GammaControlState {
        &mut self.gamma_state
    }

    fn session_locked(&mut self) -> bool {
        self.locked
    }

    fn gamma_size(&mut self, output: &smithay::output::Output) -> Option<u32> {
        self.output_gamma_size(output)
    }

    fn set_gamma(
        &mut self,
        output: &smithay::output::Output,
        ramp: Option<&crate::gamma::Ramp>,
    ) -> bool {
        self.set_output_gamma(output, ramp)
    }
}

impl crate::output_management::OutputManagementHandler for ViewportState {
    fn output_management_state(&mut self) -> &mut crate::output_management::OutputManagementState {
        &mut self.output_management_state
    }

    fn current_heads(&mut self) -> Vec<crate::output_management::Head> {
        self.heads()
    }

    fn apply_output_configuration(
        &mut self,
        changes: &[crate::output_management::HeadChange],
        test_only: bool,
    ) -> bool {
        if !test_only && self.locked {
            return false;
        }
        ViewportState::apply_output_configuration(self, changes, test_only)
    }
}

/// Something asking the session not to go idle, which is what a video player
/// does while it is playing.
///
/// Each surface is held with a count of the inhibitors still pointing at it:
/// a client may create several `zwp_idle_inhibitor_v1` objects for one
/// surface, each with its own destroy request, and destroying one must not
/// release the hold the others still have. A dead surface is dropped from the
/// list by `CompositorHandler::destroyed` and by `refresh_idle_inhibit`, so a
/// client that dies without releasing its inhibitor does not hold the screen
/// awake (or its last shm buffer mapped) for ever.
impl smithay::wayland::idle_inhibit::IdleInhibitHandler for ViewportState {
    fn inhibit(&mut self, surface: WlSurface) {
        if let Some((_, count)) = self
            .idle_inhibitors
            .iter_mut()
            .find(|(held, _)| held == &surface)
        {
            *count = count.saturating_add(1);
        } else {
            self.idle_inhibitors.push((surface, 1));
        }
        self.refresh_idle_inhibit();
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        if let Some(index) = self
            .idle_inhibitors
            .iter()
            .position(|(held, _)| held == &surface)
        {
            let count = &mut self.idle_inhibitors[index].1;
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.idle_inhibitors.swap_remove(index);
            }
        }
        self.refresh_idle_inhibit();
    }
}

/// Clients that want to know the session went idle rather than asking the
/// compositor to do something about it — a chat program marking you away.
impl smithay::wayland::idle_notify::IdleNotifierHandler for ViewportState {
    fn idle_notifier_state(
        &mut self,
    ) -> &mut smithay::wayland::idle_notify::IdleNotifierState<Self> {
        &mut self.idle_notifier_state
    }
}

/// Fractional scaling. Nothing to decide: a client asking for it is told the
/// scale of the output it is on, and the render path already works in
/// fractional coordinates.
impl smithay::wayland::fractional_scale::FractionalScaleHandler for ViewportState {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        use smithay::wayland::compositor::with_states;
        use smithay::wayland::fractional_scale::with_fractional_scale;

        // The scale of the screen this window is on, not the first one there
        // is: a client bound while its window sat on another monitor was told
        // 1.0 for ever, because this request is the only time the answer is
        // given. Before the window has been placed anywhere there is no
        // better answer than the first output's.
        let scale = self
            .output_for_surface(&surface)
            .or_else(|| self.space.outputs().next().cloned())
            .map(|output| output.current_scale().fractional_scale())
            .unwrap_or(1.0);
        with_states(&surface, |states| {
            with_fractional_scale(states, |fractional| {
                fractional.set_preferred_scale(scale);
            });
        });
    }
}

impl ViewportState {
    /// The output a surface is shown on, if it has been placed at all.
    ///
    /// Walks to the root, as `mark_dirty_for_surface` does: a client asks
    /// about the subsurface it draws video into, and only the toplevel above
    /// it has been put somewhere. Of the outputs that window touches, the one
    /// it covers most of wins — "whichever came first" answered differently
    /// depending on the order monitors were plugged in, and a window nine
    /// tenths onto the second screen was told it lived on the first. A
    /// surface with no view — a layer surface or its popup, a lock surface —
    /// resolves through whoever recorded its output when it mapped, below.
    fn output_for_surface(&self, surface: &WlSurface) -> Option<smithay::output::Output> {
        // Both `wl_subsurface` and `xdg_popup` parents: a popup's fractional
        // scale is its root's, and a root that is a layer or lock surface
        // has no view at all, which is the cases below.
        let root = crate::handlers::compositor::owning_root_surface(surface);
        if let Some(view) = self.views.find_by_surface(&root) {
            if let Some(geometry) = self.space.element_geometry(&view.window) {
                if let Some(output) = self
                    .space
                    .outputs_for_element(&view.window)
                    .into_iter()
                    .max_by_key(|output| {
                        self.space
                            .output_geometry(output)
                            .and_then(|area| area.intersection(geometry))
                            // i64, because two 4K dimensions multiplied overflow the
                            // i32 these are measured in.
                            .map(|shared| shared.size.w as i64 * shared.size.h as i64)
                            .unwrap_or(0)
                    })
                {
                    return Some(output);
                }
            }
            return None;
        }
        // A layer surface, or a popup hanging off one (nested ones inherit
        // the owner at creation — see `XdgShellHandler::new_popup`): the
        // output the layer was mapped on, recorded when it mapped. The
        // surface itself is checked too, in case the popup chain has not
        // been recorded as this root's yet.
        if let Some((output, _)) =
            crate::layer::owner(&root).or_else(|| crate::layer::owner(surface))
        {
            return Some(output);
        }
        // An `ext-session-lock` surface: keyed by the name of the output it
        // was created for, and only that output's scale is ever right for
        // it — a lock screen on the secondary HiDPI monitor was told the
        // first monitor's scale and painted at the wrong size.
        let lock_output = self.lock_surfaces.iter().find_map(|(name, lock)| {
            (lock.wl_surface() == &root || lock.wl_surface() == surface)
                .then(|| self.output_by_name(name))
                .flatten()
        });
        lock_output
    }
}

/// The window list, for anything outside the compositor.
///
/// The shell already knows every window — it is drawing them — but nothing
/// outside does, and that is what a taskbar or an alt-tab replacement written
/// as an ordinary client needs.
impl smithay::wayland::foreign_toplevel_list::ForeignToplevelListHandler for ViewportState {
    fn foreign_toplevel_list_state(
        &mut self,
    ) -> &mut smithay::wayland::foreign_toplevel_list::ForeignToplevelListState {
        &mut self.foreign_toplevel_state
    }
}

/// xdg-activation: "focus this, a token says it was asked for".
///
/// A launcher asks for a token before it starts a program, hands it over in the
/// environment, and the program presents it when its window appears — which is
/// how the window opens focused rather than behind whatever the user moved on
/// to. Without the global at all, wmenu aborts on an assertion before it draws.
///
/// The token is validated by smithay; all that is left is to honour it, and
/// only for a window the shell has been told about (`src/xdg_shell.c:546`).
impl smithay::wayland::xdg_activation::XdgActivationHandler for ViewportState {
    fn activation_state(&mut self) -> &mut smithay::wayland::xdg_activation::XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn request_activation(
        &mut self,
        _token: smithay::wayland::xdg_activation::XdgActivationToken,
        data: smithay::wayland::xdg_activation::XdgActivationTokenData,
        surface: WlSurface,
    ) {
        // A lock screen is the only thing on the desk, and no token may put
        // the keyboard behind it.
        if self.locked {
            tracing::debug!("ignoring an activation request while the session is locked");
            return;
        }

        // A token is a capability handed from one process to another, and
        // the compositor is the only place that can say who may hold it.
        // Smithay has checked that the token exists; these gates are what it
        // does not check.
        //
        // A token the compositor minted itself — the launcher's
        // XDG_ACTIVATION_TOKEN — carries no client_id. No client can produce
        // one of those, so it is honoured on the compositor's word (and the
        // age check below). A token a client minted always names its
        // client_id, and must carry a serial this compositor issued for a
        // real person's input event — whether it is activating its own
        // surface or another process's. A same-client token without one let
        // a background client raise itself at any moment, and a serial that
        // was never checked let any client name a number it was never handed
        // for a user action. Smithay does not verify the serial at all,
        // which is why the check has to happen here.
        if data.client_id.is_some() {
            let Some((serial, _seat)) = data.serial else {
                tracing::debug!("ignoring a client activation token with no input serial");
                return;
            };
            if !self.user_action_serial_valid(serial) {
                tracing::debug!(
                    "ignoring an activation token naming serial {} which was not issued for a recent input event",
                    u32::from(serial)
                );
                return;
            }
        }
        if data.timestamp.elapsed() > std::time::Duration::from_secs(10) {
            tracing::debug!("ignoring a stale activation token");
            return;
        }

        let Some(view) = self.views.find_by_surface(&surface) else {
            return;
        };
        // A window that has not been announced has no rectangle to be focused
        // into, the shell would be told to focus something it has never heard
        // of, and one parked on another workspace or hidden must not take the
        // keyboard somewhere the user cannot see.
        if !view.mapped || !view.visible {
            return;
        }
        let id = view.id;
        crate::apply::focus_view(self, id);
    }
}

crate::delegate_screencopy!(ViewportState);
crate::delegate_output_management!(ViewportState);
crate::delegate_gamma_control!(ViewportState);
crate::delegate_output_power!(ViewportState);
crate::delegate_foreign_toplevel!(ViewportState);
crate::delegate_tearing_control!(ViewportState);

/// xdg-system-bell: a client asking the desktop to make a noise.
///
/// Logged rather than sounded. There is no audio path in this compositor and
/// no configuration for what a bell should be, and a terminal that rings one
/// on every tab completion is a client that would be very sorry to be taken
/// literally. Implementing the trait is what makes the global exist, which is
/// what stops a client treating its absence as an error.
impl smithay::wayland::xdg_system_bell::XdgSystemBellHandler for ViewportState {
    fn ring(
        &mut self,
        surface: Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    ) {
        tracing::debug!("bell from {surface:?}");
    }
}

/// xdg-toplevel-tag: what a client calls its own windows.
///
/// A tag identifies one of an application's windows across restarts — its
/// terminal's scratchpad, its browser's picture-in-picture — which is exactly
/// what a session that restores a layout needs and cannot infer from a title.
/// Kept on the view so a window rule can match it.
impl smithay::wayland::xdg_toplevel_tag::XdgToplevelTagHandler for ViewportState {
    fn set_tag(
        &mut self,
        toplevel: smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        tag: String,
    ) {
        let Some(view) = self.view_for_toplevel(&toplevel) else {
            return;
        };
        tracing::debug!("view {view}: tagged {tag:?}");
        if let Some(view) = self.views.get_mut(view) {
            view.tag = Some(tag);
        }
        // The tag is the third fact `no_auto_hdr` matches on, and a client
        // tagging its window while fullscreen has no other event to re-decide
        // it by — see `title_changed`.
        self.auto_hdr_pending = true;
        if let Some(surface) = self.views.get(view).and_then(|view| view.surface()) {
            self.notify_props(&surface);
        }
    }

    fn set_description(
        &mut self,
        _toplevel: smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        _description: String,
    ) {
        // For a window switcher to show beside the title. Nothing here draws
        // one — the shell's taskbar has the title and the application — so it
        // is accepted and not kept.
    }
}

smithay::delegate_dispatch2!(ViewportState);

/// A surface exported by one client and imported by another.
///
/// Pure bookkeeping: Smithay tracks the handles and resolves an imported
/// surface to the exported one, and the only thing a compositor has to supply
/// is where that lives. What it buys is a dialog opened on another client's
/// behalf — a portal's file chooser, most often — being parented to the window
/// that asked rather than floating loose in the middle of the desktop.
impl smithay::wayland::xdg_foreign::XdgForeignHandler for ViewportState {
    fn xdg_foreign_state(&mut self) -> &mut smithay::wayland::xdg_foreign::XdgForeignState {
        &mut self.xdg_foreign_state
    }
}

/// What a window says it looks like in a list.
///
/// The icon arrives as a name to look up in the theme, or as buffers the
/// client drew, and lands in the surface's cached state on commit. The shell
/// draws the taskbar and the overview, so it is told the name and looks it up
/// itself; the buffers are ignored, because handing the page a Wayland buffer
/// means a copy per icon per frame and the name is what a themed desktop
/// wants anyway.
impl smithay::wayland::xdg_toplevel_icon::XdgToplevelIconHandler for ViewportState {
    fn set_icon(
        &mut self,
        _toplevel: smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        _wl_surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        // Double-buffered: Smithay writes `ToplevelIconCachedState::pending()`
        // and promotes it on `wl_surface.commit`, where `sync_committed_icon`
        // reads `.current()` and emits `view.props`.
    }
}

/// An X11 client that wants every key.
///
/// Games and virtual machines ask for this so that the chords they use inside
/// themselves are not taken by the desktop around them. The grab itself is
/// Smithay's; what it needs from here is which focus target the X11 surface
/// belongs to.
///
/// That target is the X11 window, not its surface. Returning
/// `KeyboardFocus::Wayland` — the shape this branch kept from before
/// `keyboard_focus.rs` grew the X11 arm — made Smithay's grab replace a
/// correct focus with a wrong one: on the first key it `set_focus`ed the
/// surface form, `X11 != Wayland` fired `leave` on the X11 window, and the X
/// server's focus went to `PointerRoot`, the exact fault that file exists to
/// prevent. A game that had just called `XGrabKeyboard` lost the one thing
/// the grab was for.
///
/// The grant is earned as well. The request carries no proof that the asking
/// client is the focused one, and a background X11 client calling
/// `XGrabKeyboard` would otherwise take every keystroke from whatever held
/// them — Smithay's grab ignores compositor focus changes while it lives, so
/// nothing could take the seat back until the client relented. The same rule
/// `allow_selection_access` applies to the clipboard: an X window may have
/// the keys while an X window holds them, and never while the session is
/// locked.
impl smithay::wayland::xwayland_keyboard_grab::XWaylandKeyboardGrabHandler for ViewportState {
    fn keyboard_focus_for_xsurface(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) -> Option<Self::KeyboardFocus> {
        let current = self.seat.get_keyboard().and_then(|k| k.current_focus());
        // The view whose window paints into this surface — the managed X11
        // case. An override-redirect window has no view; it is matched in the
        // space below, and honoured only while it already holds the keys,
        // which is what a menu taking keyboard input looks like.
        let asking = self.views.iter().find_map(|view| {
            let matches = view
                .window
                .x11_surface()
                .and_then(|x11| x11.wl_surface())
                .is_some_and(|candidate| &candidate == surface);
            matches.then(|| (view.window.clone(), true))
        });

        if let Some((window, _)) = asking {
            return xwayland_grab_focus(self.locked, current, Some(&window));
        }

        let element = self.space.elements().find_map(|element| {
            let matches = element
                .x11_surface()
                .and_then(|x11| x11.wl_surface())
                .is_some_and(|candidate| &candidate == surface);
            matches.then(|| element.clone())
        })?;
        if !self.locked && current.is_some_and(|focus| focus.surface() == surface) {
            // An override-redirect window is no view, so `for_window` refuses
            // it; `for_popup` is the one path that answers for it, and only
            // for one that expects keystrokes. The grant is still earned: the
            // window must already hold the keys, which is how a focused menu
            // takes its own keyboard grab.
            crate::keyboard_focus::KeyboardFocus::for_popup(&element)
        } else {
            None
        }
    }
}

/// Whether an X11 surface's keyboard-grab request is granted, and as what.
///
/// Free-standing so the policy is testable without a seat. The pieces:
///
/// * A locked session grants nothing. The lock surface holds the keyboard,
///   and an X grab over it is a way to take the password box's keys.
/// * The grab belongs to the keyboard's own client: the asking window must
///   be the one that already holds the focus. A background X11 client asking
///   otherwise would hold the seat for the life of its grab.
/// * Granted, it is answered with the `KeyboardFocus::X11` the seat already
///   holds, so installing the grab's focus changes nothing and `leave` is
///   never fired on the window that has the keys. That last part is what
///   makes the return the enum rather than the surface.
fn xwayland_grab_focus(
    locked: bool,
    current: Option<crate::keyboard_focus::KeyboardFocus>,
    asking: Option<&smithay::desktop::Window>,
) -> Option<crate::keyboard_focus::KeyboardFocus> {
    if locked {
        return None;
    }
    let focus = crate::keyboard_focus::KeyboardFocus::for_window(asking?)?;
    let holds = current.as_ref() == Some(&focus);
    holds.then_some(focus)
}

/// A sandbox asking for a socket of its own.
///
/// Flatpak and its like create one of these, hand the socket to the sandboxed
/// application, and every client that connects through it arrives tagged with
/// what the sandbox said about itself. The compositor does not act on the tag
/// yet — nothing here refuses a request on the strength of it — but the tag is
/// the part that cannot be added afterwards: a client that connected on the
/// ordinary socket is indistinguishable from any other for the rest of its
/// life.
///
/// The listener is a calloop source, so it goes into the same loop as the
/// compositor's own socket and produces streams the same way.
impl smithay::wayland::security_context::SecurityContextHandler for ViewportState {
    fn context_created(
        &mut self,
        source: smithay::wayland::security_context::SecurityContextListenerSource,
        context: smithay::wayland::security_context::SecurityContext,
    ) {
        tracing::info!(
            "a security context: engine {:?}, app {:?}",
            context.sandbox_engine,
            context.app_id
        );
        let inserted = self
            .loop_handle
            .insert_source(source, move |client_stream, _, state| {
                if let Err(e) = state.display_handle.insert_client(
                    client_stream,
                    std::sync::Arc::new(crate::state::ClientState {
                        security_context: Some(context.clone()),
                        ..Default::default()
                    }),
                ) {
                    tracing::warn!("a sandboxed client could not be let in: {e}");
                }
            });
        if let Err(e) = inserted {
            tracing::warn!("listening for a sandbox's clients: {e}");
        }
    }
}

/// The workspaces, which belong to the shell.
///
/// Nothing is decided here: a request from a client outside the shell is
/// forwarded as `workspace.request`, the shell does whatever it does with it,
/// and the next `workspace.list` says what happened. A shell that ignores the
/// message publishes a list nobody can change, which is a fair description of
/// a shell that has not implemented it.
impl crate::workspace::WorkspaceHandler for ViewportState {
    fn workspace_state(&mut self) -> &mut crate::workspace::WorkspaceState {
        &mut self.workspace_state
    }

    fn workspace_asked(&mut self, ask: crate::workspace::Ask) {
        use crate::workspace::Ask;
        // Like every other request a client outside the shell can make: a
        // locked session is not taking workspace mutations. The shell is not
        // drawing them, and a request forwarded through it would act on a
        // desk nobody is allowed to see.
        if self.locked {
            tracing::debug!("ignoring a workspace request while the session is locked");
            return;
        }
        let event = match ask {
            Ask::Activate(id) => viewport_ipc::event::Event::WorkspaceRequest {
                action: "activate".to_owned(),
                id: Some(id),
                name: None,
                output: None,
            },
            Ask::Deactivate(id) => viewport_ipc::event::Event::WorkspaceRequest {
                action: "deactivate".to_owned(),
                id: Some(id),
                name: None,
                output: None,
            },
            Ask::Remove(id) => viewport_ipc::event::Event::WorkspaceRequest {
                action: "remove".to_owned(),
                id: Some(id),
                name: None,
                output: None,
            },
            Ask::Assign { id, output } => viewport_ipc::event::Event::WorkspaceRequest {
                action: "assign".to_owned(),
                id: Some(id),
                name: None,
                output: Some(output),
            },
            Ask::Create { output, name } => viewport_ipc::event::Event::WorkspaceRequest {
                action: "create".to_owned(),
                id: None,
                name: Some(name),
                output: Some(output),
            },
        };
        tracing::debug!("workspace request out: {event:?}");
        self.notify(&event);
    }
}

impl crate::workspace::WorkspaceOutputs for ViewportState {
    fn workspace_outputs(&self) -> Vec<smithay::output::Output> {
        self.space.outputs().cloned().collect()
    }
}

#[cfg(test)]
mod configure_commit_tests;

/// The socketpair Wayland client the handler tests drive. Shared, because more
/// than one handler test module needs a live surface.
#[cfg(test)]
pub(crate) mod test_client;

/// The version every global in `PROTOCOL_VERSIONS` is advertised at, checked
/// against the XML shipped by the crates `Cargo.lock` pins —
/// `wayland-protocols` 0.32.13 and `wayland-protocols-wlr` 0.3.12.
///
/// An advertised version is a contract: it decides which requests and events
/// exist on the object a client gets back, and `wayland-info` prints it. A
/// global bumped in its module but not here (or in `docs/protocols.md`, which
/// carries the same table for readers) has changed that contract with nobody
/// recording it — which is exactly how a client ends up offered a request it
/// cannot make.
///
/// The numbers are literals rather than references to the modules' constants
/// on purpose: the point is to compare the audited answer against what the
/// code does, and comparing a constant with itself would not catch a bump.
///
/// `zwlr_layer_shell_v1` is Smithay's global rather than one this crate
/// creates, and it is here because the copy under `protocols/` that the
/// integration client is generated from has to say what the server serves.
#[cfg(test)]
const PROTOCOL_VERSIONS: &[(&str, u32)] = &[
    ("wp_color_manager_v1", 3),
    ("wp_color_representation_manager_v1", 1),
    ("zwlr_foreign_toplevel_manager_v1", 3),
    ("zwlr_gamma_control_manager_v1", 1),
    ("zwlr_layer_shell_v1", 5),
    ("zwlr_output_manager_v1", 4),
    ("zwlr_output_power_manager_v1", 1),
    ("zwlr_screencopy_manager_v1", 3),
    // Smithay's module creates this one at its `MANAGER_VERSION` (2), which is
    // what `wayland-protocols-wlr` 0.3.12's XML declares; the compositor does
    // not choose the number. Its objects go through `Dispatch2`, so
    // `delegate_dispatch2!(ViewportState)` below is the delegate.
    ("zwlr_virtual_pointer_manager_v1", 2),
    ("ext_workspace_manager_v1", 1),
];

#[cfg(test)]
mod protocol_version_tests {
    use super::PROTOCOL_VERSIONS;

    /// The XML copies under `protocols/`, and the interface whose version each
    /// one declares. These are the only XMLs the repository carries: every
    /// other protocol comes from the pinned crates through Smithay.
    const VENDORED: &[(&str, &str)] = &[
        (
            "zwlr_layer_shell_v1",
            include_str!("../../../../protocols/wlr-layer-shell-unstable-v1.xml"),
        ),
        (
            "zwlr_foreign_toplevel_manager_v1",
            include_str!("../../../../protocols/wlr-foreign-toplevel-management-unstable-v1.xml"),
        ),
        (
            "zwlr_output_manager_v1",
            include_str!("../../../../protocols/wlr-output-management-unstable-v1.xml"),
        ),
        (
            "zwlr_output_power_manager_v1",
            include_str!("../../../../protocols/wlr-output-power-management-unstable-v1.xml"),
        ),
    ];

    fn advertised(interface: &str) -> u32 {
        PROTOCOL_VERSIONS
            .iter()
            .find(|(name, _)| *name == interface)
            .unwrap_or_else(|| panic!("{interface} is advertised but has no entry in the table"))
            .1
    }

    /// The `version` attribute on `<interface name="...">`, which is the
    /// highest version the XML defines for that interface.
    fn xml_interface_version(xml: &str, interface: &str) -> u32 {
        let needle = format!("<interface name=\"{interface}\" version=\"");
        let start = xml
            .find(&needle)
            .unwrap_or_else(|| panic!("{interface} is not in the vendored XML"))
            + needle.len();
        let rest = &xml[start..];
        let end = rest
            .find('"')
            .unwrap_or_else(|| panic!("{interface}'s version attribute is unterminated"));
        rest[..end]
            .parse()
            .unwrap_or_else(|_| panic!("{interface}'s version is not a number"))
    }

    #[test]
    fn the_globals_this_crate_creates_match_the_table() {
        assert_eq!(
            advertised("wp_color_manager_v1"),
            crate::color_management::VERSION
        );
        assert_eq!(
            advertised("wp_color_representation_manager_v1"),
            crate::color_representation::VERSION
        );
        assert_eq!(
            advertised("zwlr_foreign_toplevel_manager_v1"),
            crate::foreign_toplevel::VERSION
        );
        assert_eq!(
            advertised("zwlr_gamma_control_manager_v1"),
            crate::gamma::VERSION
        );
        assert_eq!(
            advertised("zwlr_output_manager_v1"),
            crate::output_management::VERSION
        );
        assert_eq!(
            advertised("zwlr_output_power_manager_v1"),
            crate::output_power::VERSION
        );
        assert_eq!(
            advertised("zwlr_screencopy_manager_v1"),
            crate::screencopy::VERSION
        );
        assert_eq!(
            advertised("ext_workspace_manager_v1"),
            crate::workspace::VERSION
        );
    }

    #[test]
    fn the_vendored_xml_declares_the_version_the_table_pins() {
        // The integration client is generated from these files, so a stale
        // copy is a client built against a different contract than the one
        // the compositor serves. `wlr-layer-shell` drifted that way once: the
        // vendored XML sat at version 4 while the pinned crate, and the
        // global Smithay creates from it, had moved to 5.
        for (interface, xml) in VENDORED {
            assert_eq!(
                xml_interface_version(xml, interface),
                advertised(interface),
                "the vendored {interface} XML disagrees with the version the compositor advertises"
            );
        }
    }
}

#[cfg(test)]
mod grab_focus_tests {
    use super::*;

    /// A `KeyboardFocus` over a real X11 window cannot be built in a unit
    /// test — it needs a live Xwm — so the refusals that need no object
    /// identity are asserted here. The grant-with-resolution half is
    /// exercised end to end by tests/xwayland-grab.test.sh, which drives a
    /// real compositor: an unfocused window's grab is refused, the focused
    /// one's granted, and no focusout fires on the window that holds the
    /// keys.
    #[test]
    fn a_locked_or_unfocused_grab_is_refused() {
        // A locked session grants nothing, asking window or not.
        assert_eq!(xwayland_grab_focus(true, None, None), None);
        // An unlocked session with no focus grants nothing: the grab would be
        // the first holder of keys nobody gave away.
        assert_eq!(xwayland_grab_focus(false, None, None), None);
    }
}

#[cfg(test)]
mod handler_policy_tests {
    use super::test_client::Harness;
    use super::ViewportState;

    /// Every keyboard-focus change must move the primary-selection focus
    /// along with the clipboard's. Smithay only offers the current selection
    /// to a client when told its focus moved; setting just the data-device
    /// focus left every client with no primary-selection offer to paste from.
    #[test]
    fn focus_changes_move_the_primary_selection_focus_too() {
        let src = include_str!("mod.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn focus_changed(")
            .expect("SeatHandler::focus_changed");
        let rest = &src[start..];
        let end = rest.find("\n    }\n").expect("the end of focus_changed");
        let body = &rest[..end];
        assert!(
            body.contains("set_data_device_focus(dh, seat, client.clone())"),
            "the clipboard focus still follows the keyboard"
        );
        assert!(
            body.contains("set_primary_focus(dh, seat, client)"),
            "the primary-selection focus has to follow it too"
        );
    }

    /// `ext-workspace-v1` mutations from outside the shell are forwarded as
    /// `workspace.request`; a locked session must not forward them.
    #[test]
    fn workspace_requests_are_refused_while_locked() {
        let src = include_str!("mod.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn workspace_asked(")
            .expect("WorkspaceHandler::workspace_asked");
        let rest = &src[start..];
        let end = rest.find("\n    }\n").expect("the end of workspace_asked");
        let body = &rest[..end];
        let guard = body.find("if self.locked {").expect("a lock guard");
        let notify = body.find("self.notify(&event)").expect("the forward");
        assert!(
            guard < notify,
            "the lock guard must return before the request is forwarded"
        );
        assert!(body[guard..notify].contains("return;"));
    }

    /// Two `zwp_idle_inhibitor_v1` objects on one surface are two holds:
    /// destroying one (its own destroy request) must leave the other active.
    /// A dead surface must release its holds and any cursor hint at once —
    /// a held `WlSurface` pins the last committed shm buffer and its pool.
    #[test]
    fn idle_inhibitors_on_one_surface_are_counted_and_dropped_with_it() {
        use smithay::wayland::compositor::CompositorHandler;

        let mut h = Harness::new("idle-refcount");
        let (id, surface, _xdg, _top, _buf) = h.create_and_map(100, 80, "idle");
        let qh = h.queue.handle();
        let manager = h
            .client
            .idle_inhibit
            .as_ref()
            .expect("idle inhibit manager")
            .clone();
        let first = manager.create_inhibitor(&surface, &qh, ());
        let second = manager.create_inhibitor(&surface, &qh, ());
        h.pump();
        assert_eq!(h.state.idle_inhibitors.len(), 1);
        assert_eq!(
            h.state.idle_inhibitors[0].1, 2,
            "two inhibitors on one surface count twice"
        );

        first.destroy();
        h.pump();
        assert_eq!(
            h.state.idle_inhibitors.len(),
            1,
            "destroying one inhibitor leaves the other holding the surface"
        );
        assert_eq!(h.state.idle_inhibitors[0].1, 1);

        let server_surface = h
            .state
            .views
            .get(id)
            .and_then(|view| view.surface())
            .expect("view surface");
        h.state.cursor_position_hint = Some((server_surface.clone(), (10.0, 10.0).into()));
        <ViewportState as CompositorHandler>::destroyed(&mut h.state, &server_surface);
        assert!(
            h.state.idle_inhibitors.is_empty(),
            "a destroyed surface releases every idle hold on it"
        );
        assert!(
            h.state.cursor_position_hint.is_none(),
            "a destroyed surface drops the cursor hint it owned"
        );

        second.destroy();
        h.pump();
        assert!(h.state.idle_inhibitors.is_empty());
    }

    fn focus(h: &mut Harness, id: u32) {
        h.state
            .handle_request(viewport_ipc::Request::ViewFocus { id });
        h.pump();
        assert_eq!(h.state.focused, id, "focusing view {id} did not take");
    }

    fn mint_token(h: &mut Harness, serial: Option<u32>) -> String {
        let qh = h.queue.handle();
        let activation = h
            .client
            .activation
            .as_ref()
            .expect("xdg activation manager")
            .clone();
        let seat = h.client.seat.as_ref().expect("seat").clone();
        let token = activation.get_activation_token(&qh, ());
        if let Some(serial) = serial {
            token.set_serial(serial, &seat);
        }
        token.set_app_id("policy-test".to_owned());
        token.commit();
        h.pump();
        h.client.activation_tokens.pop().expect("token done event")
    }

    /// A same-client activation token without a serial, and one naming a
    /// serial the compositor never issued for a recent user action, must not
    /// move focus. A real recent input serial does.
    #[test]
    fn activation_tokens_need_a_real_recent_input_serial() {
        let mut h = Harness::new("activation-serial");
        let (id_a, surface_a, _xa, _ta, _ba) = h.create_and_map(200, 150, "acts-a");
        let (id_b, _surface_b, _xb, _tb, _bb) = h.create_and_map(200, 150, "acts-b");
        h.layout(id_a, 200, 150, false);
        h.layout(id_b, 200, 150, false);
        h.pump();
        focus(&mut h, id_b);
        let activation = h
            .client
            .activation
            .as_ref()
            .expect("xdg activation manager")
            .clone();

        // Same client, no serial: a background window raising itself.
        let token = mint_token(&mut h, None);
        activation.activate(token, &surface_a);
        h.pump();
        assert_eq!(
            h.state.focused, id_b,
            "a same-client token with no input serial must not steal focus"
        );

        // A serial with the right shape that this compositor never issued for
        // a user action is not evidence of one.
        let token = mint_token(&mut h, Some(0xDEAD_BEEF));
        activation.activate(token, &surface_a);
        h.pump();
        assert_eq!(
            h.state.focused, id_b,
            "an unverified serial must not steal focus"
        );

        // A user action happened; its serial is honoured.
        h.state.inject_button(0x110, true);
        let serial = u32::from(
            h.state
                .user_action_serials
                .last()
                .expect("the button press was recorded")
                .0,
        );
        let token = mint_token(&mut h, Some(serial));
        activation.activate(token, &surface_a);
        h.pump();
        assert_eq!(
            h.state.focused, id_a,
            "a token with a real recent input serial focuses its window"
        );
    }

    /// The launcher's own token carries no client_id and no serial: it cannot
    /// be minted by a client, so it is honoured on the compositor's word.
    #[test]
    fn a_compositor_minted_token_is_honoured_without_a_serial() {
        let mut h = Harness::new("activation-external");
        let (id_a, surface_a, _xa, _ta, _ba) = h.create_and_map(200, 150, "acte-a");
        let (id_b, _surface_b, _xb, _tb, _bb) = h.create_and_map(200, 150, "acte-b");
        h.layout(id_a, 200, 150, false);
        h.layout(id_b, 200, 150, false);
        h.pump();
        focus(&mut h, id_b);
        let token = {
            let (token, _) = h.state.xdg_activation_state.create_external_token(
                smithay::wayland::xdg_activation::XdgActivationTokenData::default(),
            );
            token.as_str().to_owned()
        };
        let activation = h
            .client
            .activation
            .as_ref()
            .expect("xdg activation manager")
            .clone();
        activation.activate(token, &surface_a);
        h.pump();
        assert_eq!(
            h.state.focused, id_a,
            "the launcher's own token is trusted without a serial"
        );
    }

    /// Neither xdg-activation nor foreign-toplevel activation may move the
    /// keyboard to a window the shell has hidden (another workspace).
    #[test]
    fn activation_refuses_hidden_windows() {
        let mut h = Harness::new("activation-hidden");
        let (id_a, surface_a, _xa, _ta, _ba) = h.create_and_map(200, 150, "acth-a");
        let (id_b, _surface_b, _xb, _tb, _bb) = h.create_and_map(200, 150, "acth-b");
        h.layout(id_a, 200, 150, false);
        h.layout(id_b, 200, 150, false);
        h.pump();
        focus(&mut h, id_b);
        h.state.inject_button(0x110, true);
        let serial = u32::from(h.state.user_action_serials.last().unwrap().0);
        let activation = h
            .client
            .activation
            .as_ref()
            .expect("xdg activation manager")
            .clone();

        h.state.views.get_mut(id_a).unwrap().visible = false;
        let token = mint_token(&mut h, Some(serial));
        activation.activate(token, &surface_a);
        h.pump();
        assert_eq!(
            h.state.focused, id_b,
            "xdg-activation must not focus a hidden window"
        );
        <ViewportState as crate::foreign_toplevel::ForeignToplevelHandler>::activate_toplevel(
            &mut h.state,
            id_a,
        );
        h.pump();
        assert_eq!(
            h.state.focused, id_b,
            "foreign-toplevel activation must not focus a hidden window"
        );

        // Shown again, the same window can take focus.
        h.state.views.get_mut(id_a).unwrap().visible = true;
        <ViewportState as crate::foreign_toplevel::ForeignToplevelHandler>::activate_toplevel(
            &mut h.state,
            id_a,
        );
        h.pump();
        assert_eq!(h.state.focused, id_a);
    }
}
