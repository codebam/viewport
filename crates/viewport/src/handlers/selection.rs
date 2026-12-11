// SPDX-License-Identifier: GPL-3.0-or-later
//
// Selection, clipboard, drag-and-drop, primary-selection, and data-control
// handlers.

use smithay::input::dnd::{DnDGrab, DndGrabHandler, GrabType, Source};
use smithay::input::pointer::Focus;
use smithay::input::Seat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::Serial;
use smithay::wayland::selection::data_device::{
    DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};

use crate::state::ViewportState;

/// Selections: what is copied, and who owns what the compositor is offering.
///
/// Two unrelated things set a server-side selection here — an X client, whose
/// data comes back through the XWM, and the clipboard history, whose data the
/// compositor is already holding — so the user data says which. Before there
/// was a history there was only one of them, and `()` was enough.
impl SelectionHandler for ViewportState {
    type SelectionUserData = crate::clipboard::Owner;

    /// Somebody copied something.
    ///
    /// Two audiences hear about it, and the first is not optional. Xwayland
    /// has its own idea of who owns the X11 selection and no way to learn
    /// about a Wayland client's copy except being told: nothing else takes the
    /// X11 CLIPBOARD on its behalf. Untold, a copy made in a Wayland client
    /// leaves the X11 clipboard owned by nobody, and every X11 application
    /// pasting out of it — Steam's text fields, a browser's URL bar, an X
    /// terminal — reads nothing at all. The other direction is Xwayland's own
    /// news, and comes in through `XwmHandler::new_selection`.
    ///
    /// The clipboard is also where a remote desktop session keeps a claim,
    /// and a real local source takes that claim away whatever it offers and
    /// whether or not this end keeps history for it: a stale claim is what
    /// lets the remote side answer a transfer that a local copy has already
    /// replaced.
    ///
    /// The history is narrower: only the clipboard, and only text. Recording
    /// the primary selection would mean an entry for every word dragged over
    /// with a mouse. A `None` source is a client giving the selection up, and
    /// that is passed on rather than skipped: releasing Xwayland's claim is
    /// how the X11 clipboard stops answering with what nobody is offering.
    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<smithay::wayland::selection::SelectionSource>,
        _seat: Seat<Self>,
    ) {
        // Ahead of the returns below: Xwayland is owed this for every
        // selection, whether or not it is the clipboard and whether or not
        // this end keeps a history of it.
        if let Some(xwm) = self.xwm.as_mut() {
            let mimes = source.as_ref().map(|source| source.mime_types());
            if let Err(e) = xwm.new_selection(ty, mimes) {
                tracing::warn!("could not hand the selection to Xwayland: {e}");
            }
        }

        if ty != SelectionTarget::Clipboard {
            return;
        }
        let Some(source) = source else { return };
        let mimes = source.mime_types();
        let mime = crate::clipboard::Clipboard::text_mime(&mimes);

        // The local client owns the selection now, whichever remote session
        // claimed it before. Announced from the bus watcher rather than here:
        // the announcement is about who owns the selection, and the history's
        // text-only recording below must not decide whether the remote side is
        // told it lost it.
        crate::screencast::remote::local_selection_changed(mimes);

        if !self.clipboard.enabled() {
            return;
        }
        let Some(mime) = mime else {
            // An image, a file list, an application's private type. Not an
            // error and not worth a line: a screenshot tool puts one on the
            // clipboard every time it runs.
            return;
        };

        // Asked for on the next turn of the loop rather than here, and this
        // is not tidiness. Smithay calls this handler *before* it stores the
        // new selection on the seat, so a request made now is answered by the
        // client that owned the clipboard a moment ago: the history came out
        // one copy behind, and the thing just copied never appeared in it at
        // all until something else was copied over it.
        if self.locked {
            return;
        }
        self.loop_handle
            .insert_idle(move |state| state.capture_clipboard(mime));
    }

    /// A client is pasting from a selection the compositor owns.
    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: std::os::unix::io::OwnedFd,
        _seat: Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        if self.locked {
            return;
        }
        match user_data {
            // An X client owns it, so the bytes come back over the X
            // connection. Without this the compositor advertised the X
            // selection to every Wayland client and then answered nothing when
            // one asked: copying in an X application and pasting in a Wayland
            // one did nothing at all.
            crate::clipboard::Owner::Xwayland => {
                let Some(xwm) = self.xwm.as_mut() else { return };
                if let Err(e) = xwm.send_selection(ty, mime_type, fd) {
                    tracing::warn!("could not hand over the X selection: {e}");
                }
            }
            // Ours, out of the history, and already in memory.
            crate::clipboard::Owner::History => {
                // `current` is the entry the picker handed over. A selection
                // the compositor took because a remote session copied fills
                // the history but not that field, so fall back to the newest
                // entry — otherwise a local paste after a remote copy had
                // nothing to serve.
                let text = self.clipboard.current().or_else(|| {
                    self.clipboard
                        .entries()
                        .first()
                        .map(|entry| entry.text.clone())
                });
                let Some(text) = text else {
                    return;
                };
                crate::clipboard::serve(text, fd);
            }
        }
    }
}

impl DataDeviceHandler for ViewportState {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl DndGrabHandler for ViewportState {}

impl WaylandDndGrabHandler for ViewportState {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        _icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        match type_ {
            GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    source.cancel();
                    return;
                };
                let Some(start_data) = pointer.grab_start_data() else {
                    source.cancel();
                    return;
                };
                let grab = DnDGrab::new_pointer(&self.display_handle, start_data, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            // The same thing a finger down, because a touchscreen drag is the
            // same gesture as a pointer one and a client that started it has
            // no way to tell which device it came from. The only difference is
            // that a touch grab takes no focus policy: there is no pointer to
            // leave behind, so the grab decides focus on its own.
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else {
                    source.cancel();
                    return;
                };
                let Some(start_data) = touch.grab_start_data() else {
                    source.cancel();
                    return;
                };
                let grab = DnDGrab::new_touch(&self.display_handle, start_data, source, seat);
                touch.set_grab(self, grab, serial);
            }
        }
    }
}

/// Middle-click paste: a second clipboard, separate from the ordinary one.
impl smithay::wayland::selection::primary_selection::PrimarySelectionHandler for ViewportState {
    fn primary_selection_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::primary_selection::PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

/// Clipboard managers, which need to watch selections they do not own — that
/// is the whole job of one, and the ordinary data-device protocol deliberately
/// does not allow it.
impl smithay::wayland::selection::wlr_data_control::DataControlHandler for ViewportState {
    fn data_control_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::wlr_data_control::DataControlState {
        &mut self.data_control_state
    }
}

impl smithay::wayland::selection::ext_data_control::DataControlHandler for ViewportState {
    fn data_control_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::ext_data_control::DataControlState {
        &mut self.ext_data_control_state
    }
}
