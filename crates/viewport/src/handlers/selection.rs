// SPDX-License-Identifier: GPL-3.0-or-later
//
// Selection, clipboard, drag-and-drop, primary-selection, and data-control
// handlers.

use smithay::input::dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source};
use smithay::input::pointer::Focus;
use smithay::input::Seat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Serial};
use smithay::wayland::selection::data_device::{
    DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};

use crate::clipboard::{Clipboard, Holder, Owner};
use crate::state::ViewportState;

/// What an X client's claim on the clipboard does to the selection the
/// compositor is offering.
///
/// X allows a client to own a selection and offer no target at all, and
/// Xwayland reports that arrival as an empty type list. There is nothing to
/// serve from such a claim, so installing it would answer the next Wayland
/// paste with an offer that has no bytes behind it — and would drop whatever
/// the compositor was already holding, which for a paste out of the history is
/// the entry the user just chose. So the two answers are named, and the
/// handler asks rather than deciding inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    /// The X client owns the clipboard now: its bytes are the newest copy.
    Take,
    /// Nothing to take. The compositor keeps the offer it is already making.
    Keep,
}

/// Who owns the clipboard after an X client claims it, given who holds it now.
///
/// The compositor's own offer wins over an X11 one that has nothing behind it,
/// and only in that case: an X client that really copied something owns the
/// X11 selection and has to be advertised, or a Wayland paste after an X copy
/// — the direction Xwayland exists for — stops working. The asymmetry is the
/// point. A history entry is still the text somebody picked, while an empty X
/// claim is a selection that vanished between the X client taking it and this
/// message arriving.
///
/// A Wayland client's own selection is not the compositor's to keep, so an X
/// claim always takes that one: from then on the X side holds the clipboard
/// and a paste is answered from there.
pub(crate) fn x11_claim(holder: Holder, mimes: &[String]) -> Claim {
    match holder {
        Holder::History if mimes.is_empty() => Claim::Keep,
        _ => Claim::Take,
    }
}

/// The types to put back on the X11 selection after an X client's claim has
/// been answered with [`Claim::Keep`], or `None` when there is nothing to put
/// back.
///
/// Keeping the compositor's offer is only half of that answer, because the two
/// sides do not agree about who owns the clipboard any more. The X server
/// handed CLIPBOARD to the claimant, and the claimant has nothing behind it: an
/// X application pasting from there reads nothing at all, while a Wayland one
/// still reads the entry the compositor is offering. Handing Xwayland the types
/// the compositor is serving takes the X11 selection back on its behalf — the
/// same call `offer_clipboard` makes when it puts the entry on the clipboard in
/// the first place — so both sides are offering the same thing again.
///
/// An X client that really copied something owns the X11 selection already and
/// needs no help, and a claim with no types to put back is not a selection to
/// assert.
pub(crate) fn x11_reassert(claim: Claim, offered: &[String]) -> Option<Vec<String>> {
    match claim {
        Claim::Take => None,
        Claim::Keep => Some(offered.to_vec()).filter(|mimes| !mimes.is_empty()),
    }
}

/// Whether Xwayland's news — its selection is gone — applies to the selection
/// the seat holds.
///
/// Only while the seat still names Xwayland. The X client that exits may have
/// been the owner before the user pasted out of the history, and the
/// compositor is the owner now: clearing on that news would wipe a live
/// selection the X side never had. A client's own selection is not
/// Xwayland's to clear either, and a holder the compositor cannot name is
/// answered by the same "no" rather than by a guess.
pub(crate) fn x11_may_retract(holder: Holder) -> bool {
    holder == Holder::Xwayland
}

/// Whether an X paste is answered from the history the compositor holds.
///
/// Only the compositor's own offer can be: its bytes are in memory, while
/// every other holder's are a client's to send, which the seat does by
/// itself. The question is asked here because an X paste reaches the seat
/// through `request_data_device_client_selection` — which serves client
/// offers only and refuses the compositor's own with `ServerSideSelection`,
/// dropping the fd — so the handler has to know before it asks whether the
/// answer is its own to give.
pub(crate) fn x11_paste_from_history(holder: Holder) -> bool {
    holder == Holder::History
}

/// An X claim on the clipboard, guarded on the ways the Wayland one is.
///
/// Three paths do the same work here and only the Wayland ones were guarded:
/// serving a paste and claiming the selection both have to stop behind the
/// lock screen, and claiming includes the empty-claim arm — replacing the
/// compositor's own offer while locked destroys a live History offer for an
/// empty X claim. `locked` is one bool: the session's, not the claim's. The
/// answer paths are separate because a refusal to *serve* is not a refusal to
/// *install*: `AnswerFromX` serves nothing, `ServeHistoryText` serves memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum X11SelectionGate {
    ServeHistoryText,
    AnswerFromX,
    Refuse,
}

/// Whether an X paste is answered under the lock screen's rules.
pub(crate) fn x11_paste_gate(locked: bool, holder: Holder) -> X11SelectionGate {
    if locked {
        return X11SelectionGate::Refuse;
    }
    if x11_paste_from_history(holder) {
        X11SelectionGate::ServeHistoryText
    } else {
        X11SelectionGate::AnswerFromX
    }
}

/// Whether an X claim may install at all while locked: `Claim::Keep` (the
/// empty claimant with the history standing) re-asserts the compositor's own
/// offer back over the X side, so it may proceed; `Claim::Take` replaces the
/// selection, so it must not — in particular it must not destroy a live
/// History offer. The capture below is never taken while locked.
pub(crate) fn x11_claim_gate(locked: bool, claim: Claim) -> bool {
    !locked || claim == Claim::Keep
}

/// Whether an X copy is read back into the history.
///
/// The claim that decides it is [`x11_claim`]'s: [`Claim::Keep`] is an X client
/// offering nothing, with the history standing — there is nothing to read, and
/// the locked session's only untaken arm. `Take` with a text mime is a real
/// copy. The mime is [`Clipboard::text_mime`]'s preference order, so an X
/// `UTF8_STRING`/`STRING` is asked for in the spelling the X side offered.
pub(crate) fn x11_capture(claim: Claim, mimes: &[String]) -> Option<String> {
    match claim {
        Claim::Keep => None,
        Claim::Take => Clipboard::text_mime(mimes),
    }
}

/// The text a paste out of the compositor's own selection is served.
///
/// The rule itself is `Clipboard::paste_text`, because turning the history off
/// asks the same question — see `ViewportState::retract_clipboard`.
pub(crate) fn paste_text(clipboard: &Clipboard) -> Option<String> {
    clipboard.paste_text()
}

/// What each of the session's selections offers, kept for the one audience
/// that can arrive late.
///
/// Xwayland is told about a selection as it is made — that telling is the
/// whole bridge — but it does not exist for the first moments of a session:
/// the server is spawned at startup and reports Ready once it has connected,
/// and a copy made in the meantime reaches `SelectionHandler::new_selection`
/// with `xwm` still `None`. There is nobody to tell, the copy is never sent to
/// the X server at all, and the X11 clipboard then answers nothing until
/// something else is copied — for the user who copied a password out of a
/// terminal at login, that is a paste which fails silently minutes later.
///
/// So the offer itself is recorded here, by every path that makes one, and
/// made again to the window manager the moment it starts; see
/// `ViewportState::announce_selection_to_xwayland`. Only the mime types: the
/// bytes stay the source's, because both directions of a transfer are already
/// routed for a copy that arrived while Xwayland was up.
#[derive(Debug, Default)]
pub(crate) struct Offers {
    clipboard: Option<Vec<String>>,
    primary: Option<Vec<String>>,
}

impl Offers {
    /// Record what `ty` offers now; `None` is a selection given up.
    pub(crate) fn record(&mut self, ty: SelectionTarget, mimes: Option<Vec<String>>) {
        match ty {
            SelectionTarget::Clipboard => self.clipboard = mimes,
            SelectionTarget::Primary => self.primary = mimes,
        }
    }

    /// What `ty` offers, or `None` if nothing is being offered there.
    pub(crate) fn of(&self, ty: SelectionTarget) -> Option<&[String]> {
        match ty {
            SelectionTarget::Clipboard => self.clipboard.as_deref(),
            SelectionTarget::Primary => self.primary.as_deref(),
        }
    }
}

/// Whether a selection held by `holder` may be re-offered to an Xwayland that
/// has just started.
///
/// Everything the compositor can serve may: the history is in memory, and a
/// Wayland client's source is still there to be asked for the bytes. A
/// selection an X client owns may not, and not because of ownership etiquette:
/// its bytes live in that client's own X connection, and the window manager
/// that has just started has no X11 owner to fetch them from, so announcing
/// them would promise an X paste that could not be answered. That case cannot
/// arise on a first start — the X client needs a running Xwayland to have
/// copied anything — and the answer is written down so a future restart of the
/// server does not inherit the mistake.
pub(crate) fn announceable(holder: Holder) -> bool {
    holder != Holder::Xwayland
}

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
        // Behind the lock screen a new selection must not broadcast at all:
        // not to Xwayland (whose clients could then enumerate the locked
        // session's copy), not to a remote desktop session, and not into
        // the history offer this copy replaces. All three used to happen
        // before the locked check that only guarded the history capture,
        // so any client that could set a selection while locked — the
        // lock screen is the only client the user is talking to, and every
        // other one is behind it — could announce its copy to both and
        // retire the picked history entry. The seat's selection itself is
        // Smithay's to install; serving it is already refused while locked
        // (`send_selection`, `allow_client_selection_receive`), so refusing
        // the announcements leaves the lock exactly as isolated as the
        // serving side already was.
        if self.locked {
            tracing::debug!("selection: a new selection arrived while locked; not announced");
            return;
        }
        // Ahead of the returns below: Xwayland is owed this for every
        // selection, whether or not it is the clipboard and whether or not
        // this end keeps a history of it.
        //
        // Recorded before the window manager is looked for, and recorded even
        // when there is none to tell: Xwayland starts after the session does,
        // and the first copy of a session usually gets there first. That is
        // the copy this record exists for — `announce_selection_to_xwayland`
        // says it again once the server is ready, rather than leaving the X11
        // clipboard empty until something else is copied.
        let mimes = source.as_ref().map(|source| source.mime_types());
        self.selection_offers.record(ty, mimes.clone());
        if let Some(xwm) = self.xwm.as_mut() {
            if let Err(e) = xwm.new_selection(ty, mimes) {
                tracing::warn!("could not hand the selection to Xwayland: {e}");
            }
        }
        // And flush it: the announcement above is only buffered until the X
        // connection is flushed; deliver it now (see
        // `deliver_xwayland_selection`), or an immediate X paste reads empty
        // until unrelated X traffic happens. The announcement sits in
        // Xwayland's write buffer until an X event wakes its thread, so
        // without this round-trip an X11 application pasting right after a
        // Wayland copy reads nothing until something unrelated happens on
        // the X side. The flush was owed only by the history offer/retract
        // paths; every selection is owed it now.
        self.deliver_xwayland_selection();

        if ty != SelectionTarget::Clipboard {
            return;
        }
        // The compositor's own offer stops being the seat's selection here,
        // whoever set this one — a Wayland client, a clipboard manager, or a
        // client giving the selection up entirely — and the paste mark that
        // belongs to it goes with it. This, not `record`, is where the mark
        // ends: the capture of the new selection arrives an idle and a reader
        // thread later, and a capture of the selection from *before* a paste
        // can land after it.
        self.clipboard.offer_ended();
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
        //
        // The source this handler was handed goes with the request, so the
        // idle asks *that* client and not whatever the seat holds when it
        // runs: two rapid copies used to lose the first (the idle read the
        // second), and a picker paste in between made the capture fail
        // outright against the compositor's own offer. `source` is moved in
        // whole — it is the clone the handler was given and this is its one
        // use. The lock can still fall between this turn and the idle, so
        // the refusal lives in `capture_clipboard` itself, which is where
        // the read actually starts.
        self.loop_handle
            .insert_idle(move |state| state.capture_clipboard(mime, source));
    }

    /// Whether a receive on a client-owned selection is served now.
    ///
    /// `send_selection` below only ever sees the compositor's own offers —
    /// Smithay talks to a client-owned source directly — so the locked
    /// refusal has to live here too, or the clipboard copied before the lock
    /// stays readable through a wlr/ext-data-control device for the whole
    /// lock. A refused receive drops its fd, the same as an unknown mime.
    fn allow_client_selection_receive(&self) -> bool {
        !self.locked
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
            Owner::Xwayland => {
                let Some(xwm) = self.xwm.as_mut() else { return };
                if let Err(e) = xwm.send_selection(ty, mime_type, fd) {
                    tracing::warn!("could not hand over the X selection: {e}");
                }
            }
            // Ours, out of the history, and already in memory.
            Owner::History => {
                let Some(text) = paste_text(&self.clipboard) else {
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

/// Drag and drop: a drag carries a source of its own, and neither way it can
/// end touches what the session has copied.
///
/// Both hooks are here, rather than left to the trait's defaults, because this
/// is the compositor's one chance to break the clipboard on a gesture nobody
/// meant as a copy. Smithay releases the grab itself — the pointer or touch
/// comes back to the surface under it, and the icon goes with the drag — so
/// there is nothing to tidy up, and in particular nothing to clear: the
/// selection a cancelled drag was carrying is what somebody copied before it.
impl DndGrabHandler for ViewportState {
    /// The drag was released, over a target that accepted the drop or one
    /// that did not.
    ///
    /// A drop moves data into one client; it is not a copy on the clipboard,
    /// so the session's selection stays what it was.
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
    }

    /// The drag was abandoned rather than released.
    ///
    /// The grab is already gone by the time this runs. A cancelled drag moved
    /// data nowhere, and "helpfully" clearing the selection here would mean
    /// changing your mind mid-drag costs you what you last copied.
    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {}
}

impl WaylandDndGrabHandler for ViewportState {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        _icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        // Behind the lock screen no drag starts. A grab taken here would
        // receive the pointer/touch stream the lock screen is owed — the
        // lock paths release every grab, but nothing released them again
        // after this one, and a DnD grab forwards motion and the drop
        // itself to its source client. Cancelling the source is the
        // protocol's own "no": the dragging client is told it is over
        // rather than left waiting on a grab that never comes.
        if self.locked {
            source.cancel();
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mimes(list: &[&str]) -> Vec<String> {
        list.iter().map(|mime| (*mime).to_owned()).collect()
    }

    /// An X client can own a selection and offer nothing at all, and Xwayland
    /// reports that as an empty type list. It must not take the clipboard from
    /// a paste out of the history: there is nothing behind it to serve, and
    /// the history entry is the text the user just chose.
    #[test]
    fn an_x_claim_with_nothing_behind_it_cannot_take_the_history() {
        assert_eq!(x11_claim(Holder::History, &[]), Claim::Keep);
        assert_eq!(
            x11_claim(Holder::History, &mimes(&["image/png"])),
            Claim::Take,
            "an X client that really copied something owns the selection"
        );
        assert_eq!(
            x11_claim(Holder::History, &mimes(&["UTF8_STRING"])),
            Claim::Take
        );
    }

    /// And the other way round is decided too: with no compositor offer to
    /// protect, an X claim takes the selection whether or not it has anything
    /// to offer — a Wayland client's own copy is not the compositor's to keep.
    #[test]
    fn an_x_claim_takes_a_selection_the_compositor_does_not_hold() {
        assert_eq!(x11_claim(Holder::Client, &[]), Claim::Take);
        assert_eq!(
            x11_claim(Holder::Client, &mimes(&["text/plain"])),
            Claim::Take
        );
        assert_eq!(x11_claim(Holder::Xwayland, &[]), Claim::Take);
        assert_eq!(
            x11_claim(Holder::Xwayland, &mimes(&["STRING"])),
            Claim::Take
        );
    }

    /// Keeping the compositor's offer is half the answer to an empty X claim.
    /// The X server believes the claimant owns CLIPBOARD, so the types the
    /// history is serving have to go back to Xwayland or an X application
    /// pasting reads nothing while the Wayland side still holds the entry.
    #[test]
    fn a_kept_claim_puts_the_compositors_types_back_on_the_x11_selection() {
        let offered = mimes(&["text/plain;charset=utf-8", "UTF8_STRING"]);
        assert_eq!(
            x11_reassert(Claim::Keep, &offered),
            Some(offered.clone()),
            "the X11 selection goes back to the offer the compositor is making"
        );
        assert_eq!(
            x11_reassert(Claim::Take, &offered),
            None,
            "an X client that really copied something owns the X11 selection already"
        );
        assert_eq!(
            x11_reassert(Claim::Keep, &[]),
            None,
            "nothing to put back is not a selection to assert"
        );
    }

    /// An X paste of the compositor's own offer is the one the handler has to
    /// answer itself. Every other holder is a client's to send, and asking the
    /// seat for those is what already worked.
    #[test]
    fn only_the_compositors_own_offer_is_served_from_memory() {
        assert!(x11_paste_from_history(Holder::History));
        assert!(
            !x11_paste_from_history(Holder::Client),
            "a Wayland client's selection is sent by that client, not from the history"
        );
        assert!(
            !x11_paste_from_history(Holder::Xwayland),
            "Xwayland answers its own offer, and this is not the history's to serve"
        );
    }

    /// Xwayland's news that its selection is gone only applies while it is
    /// still the owner. An X client exiting after the user pasted out of the
    /// history must not wipe the selection the compositor holds.
    #[test]
    fn only_xwaylands_own_offer_answers_to_xwayland() {
        assert!(x11_may_retract(Holder::Xwayland));
        assert!(
            !x11_may_retract(Holder::History),
            "a paste out of the history outlives the X client that had the selection before it"
        );
        assert!(
            !x11_may_retract(Holder::Client),
            "a Wayland client's selection is not Xwayland's to clear"
        );
    }

    /// The seat's user data names the compositor's own offers only. Anything
    /// else — a client's own selection, and any value this build does not
    /// recognise — is a client's, which is the answer that serves and clears
    /// nothing on somebody else's behalf and cannot panic.
    #[test]
    fn a_holder_the_compositor_cannot_name_is_a_clients() {
        assert_eq!(Holder::of(None), Holder::Client);
        assert_eq!(Holder::of(Some(&Owner::History)), Holder::History);
        assert_eq!(Holder::of(Some(&Owner::Xwayland)), Holder::Xwayland);
    }

    /// What a paste is served, and what happens when the history is cleared:
    /// the offer goes with it rather than leaving a claim with nothing behind
    /// it — the client gets its pipe closed instead of a stale entry.
    #[test]
    fn clearing_the_history_drops_the_offer() {
        let mut clipboard = Clipboard::default();
        assert_eq!(paste_text(&clipboard), None, "nothing copied yet");

        clipboard.record("one".to_owned());
        assert_eq!(paste_text(&clipboard).as_deref(), Some("one"));

        clipboard.clear();
        assert_eq!(paste_text(&clipboard), None);
    }

    /// A picker's answer is what the next paste gets, even though the entry
    /// that was copied last is a different one.
    #[test]
    fn a_paste_serves_the_entry_the_picker_moved() {
        let mut clipboard = Clipboard::default();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        let older = clipboard.entries()[1].id;
        assert_eq!(clipboard.take(older).as_deref(), Some("one"));
        assert_eq!(paste_text(&clipboard).as_deref(), Some("one"));
    }

    /// A copy a remote session made fills the history but never the field a
    /// picker sets, so a local paste has to fall back to the newest entry
    /// rather than serving nothing.
    #[test]
    fn a_remote_copy_with_no_picked_entry_serves_the_newest() {
        let mut clipboard = Clipboard::default();
        clipboard.record("remote".to_owned());
        assert_eq!(clipboard.current(), None, "nobody picked this one");
        assert_eq!(paste_text(&clipboard).as_deref(), Some("remote"));
    }

    /// What a paste is served is tied to the offer, not to whatever capture
    /// last landed: a copy read back from the selection a client had before the
    /// paste must not hand the still-advertised History selection somebody
    /// else's text, and once the offer is gone the newest entry is what a paste
    /// answers.
    #[test]
    fn a_paste_is_served_the_live_offers_text() {
        let mut clipboard = Clipboard::default();
        clipboard.record("picked".to_owned());
        clipboard.record("later".to_owned());
        let id = clipboard.entries()[1].id;
        assert_eq!(clipboard.take(id).as_deref(), Some("picked"));
        clipboard.offer_made();

        // The capture of the selection from before the paste comes back now.
        assert!(clipboard.record("before".to_owned()));
        assert_eq!(paste_text(&clipboard).as_deref(), Some("picked"));

        // The clipboard changes hands, and the newest entry is what is left.
        clipboard.offer_ended();
        assert_eq!(paste_text(&clipboard).as_deref(), Some("before"));
    }

    /// The offer ends where the seat's selection is replaced, not where a
    /// capture lands, so the handler is what has to say so — a client that
    /// gives the clipboard up takes the compositor's offer with it, and the
    /// mark that named its text must not answer a later paste.
    #[test]
    fn a_selection_a_client_gives_up_ends_the_offer() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        // No control socket: this path never touches IPC, and a `None` path
        // keeps the state constructible whatever `TMPDIR` the test runner
        // points at — a `temp_dir()` socket path is rejected once the joined
        // staging path outgrows `sun_path`.
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        state.clipboard.record("picked".to_owned());
        let id = state.clipboard.entries()[0].id;
        assert_eq!(state.clipboard.take(id).as_deref(), Some("picked"));
        state.clipboard.offer_made();

        let seat = state.seat.clone();
        state.new_selection(SelectionTarget::Clipboard, None, seat);
        assert_eq!(
            state.clipboard.current(),
            None,
            "the offer went with the selection"
        );
    }

    /// Behind the lock screen a new selection announces nothing: the picked
    /// history offer is not retired, no offer is recorded for a late
    /// Xwayland, and the capture guard is not the only lock check standing
    /// between a locked-session copy and both broadcasts.
    #[test]
    fn a_selection_made_while_locked_announces_nothing() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        state.clipboard.record("picked".to_owned());
        let id = state.clipboard.entries()[0].id;
        assert_eq!(state.clipboard.take(id).as_deref(), Some("picked"));
        state.clipboard.offer_made();
        let offered = state.clipboard.current();
        assert_eq!(offered.as_deref(), Some("picked"));

        state.locked = true;
        let seat = state.seat.clone();
        state.new_selection(SelectionTarget::Clipboard, None, seat);
        assert_eq!(
            state.clipboard.current(),
            offered,
            "the history offer a locked-session copy would have retired still stands"
        );
        assert!(
            state
                .selection_offers
                .of(SelectionTarget::Clipboard)
                .is_none(),
            "and nothing was recorded to replay to a late Xwayland"
        );
    }

    /// A drag that ends, either way, leaves the selection alone. The grab is
    /// released by smithay and the icon goes with the drag; the compositor's
    /// own hooks must not clear or re-offer anything, or abandoning a drag
    /// would cost the user what they last copied.
    #[test]
    fn a_drag_that_ends_never_touches_the_selection() {
        let src = include_str!("selection.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("impl DndGrabHandler for ViewportState")
            .expect("the drag-and-drop handler");
        let end = src[start..]
            .find("impl WaylandDndGrabHandler for ViewportState")
            .expect("the Wayland drag request hook after it");
        let body = &src[start..start + end];

        assert!(
            body.contains("fn cancelled("),
            "a cancel is answered at all"
        );
        assert!(body.contains("fn dropped("), "and so is a drop");
        for forbidden in [
            "clear_data_device_selection",
            "set_data_device_selection",
            "offer_clipboard",
            "self.clipboard",
        ] {
            assert!(
                !body.contains(forbidden),
                "a finished drag must not touch the selection ({forbidden})"
            );
        }
    }

    /// A drag that cannot start releases its source instead of leaving a grab
    /// half-made: a client that asked to drag has to be told it is over, or it
    /// waits on a grab that never comes.
    #[test]
    fn a_drag_that_cannot_start_cancels_its_source() {
        let src = include_str!("selection.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src.find("fn dnd_requested").expect("the drag request hook");
        let end = src[start..]
            .find("fn primary_selection_state")
            .expect("the next handler after it");
        let body = &src[start..start + end];

        assert!(
            body.matches("source.cancel()").count() >= 2,
            "the pointer and touch paths both release a drag they cannot start"
        );
        assert!(
            body.contains("set_grab"),
            "and a drag that can start takes the grab, which is what a cancel releases"
        );
    }

    /// Behind the lock screen a drag request is cancelled before either
    /// grab is taken: the lock paths release every grab on the way in, but
    /// a grab installed *after* them — this hook had no locked check at
    /// all — would receive the lock screen's pointer or touch stream.
    #[test]
    fn a_drag_requested_while_locked_never_takes_a_grab() {
        let src = include_str!("selection.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src.find("fn dnd_requested").expect("the drag request hook");
        let end = src[start..]
            .find("fn primary_selection_state")
            .expect("the next handler after it");
        let body = &src[start..start + end];

        let locked = body.find("if self.locked").expect("the locked refusal");
        let grab = body.find("GrabType::Pointer").expect("the grab arms");
        assert!(
            locked < grab,
            "the lock refusal comes before either grab is taken"
        );
        let refusal = &body[locked..grab];
        assert!(
            refusal.contains("source.cancel()"),
            "a refused drag cancels its source rather than stranding it"
        );
    }

    /// A locked session refuses receives on client-owned selections too.
    ///
    /// `send_selection`'s locked refusal only ever sees the compositor's own
    /// offers; a client-owned source is talked to directly by Smithay, so
    /// without this gate the pre-lock clipboard stays readable through a
    /// wlr/ext-data-control device for the whole lock.
    #[test]
    fn a_locked_session_refuses_client_selection_receives() {
        let src = include_str!("selection.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn allow_client_selection_receive")
            .expect("the receive gate");
        let body = &src[start..start + 400];
        assert!(
            body.contains("!self.locked"),
            "the gate refuses while the session is locked"
        );
    }

    /// Every selection announcement to Xwayland is flushed, not only the
    /// history offer and the retraction.
    ///
    /// An ordinary Wayland copy announces through `new_selection` here; left
    /// buffered, the X server keeps the old owner until unrelated X traffic
    /// flushes the connection, and an immediate X paste reads empty or stale.
    #[test]
    fn a_wayland_copy_flushes_its_xwayland_announcement() {
        let src = include_str!("selection.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn new_selection(")
            .expect("the Wayland selection handler");
        let end = src[start..]
            .find("fn allow_client_selection_receive")
            .expect("the next handler after it");
        let body = &src[start..start + end];
        assert!(
            body.contains("deliver_xwayland_selection()"),
            "the announcement must be delivered, not left buffered"
        );
    }

    /// The offer is kept as it is made, per target, because Xwayland may not
    /// be running yet when the first copy of a session arrives — that record
    /// is the whole of what a late-arriving server is told.
    #[test]
    fn the_offer_is_kept_per_target_for_a_late_xwayland() {
        let mut offers = Offers::default();
        assert_eq!(offers.of(SelectionTarget::Clipboard), None);
        assert_eq!(offers.of(SelectionTarget::Primary), None);

        offers.record(SelectionTarget::Clipboard, Some(mimes(&["text/plain"])));
        assert_eq!(
            offers.of(SelectionTarget::Clipboard),
            Some(&mimes(&["text/plain"])[..])
        );
        assert_eq!(
            offers.of(SelectionTarget::Primary),
            None,
            "the clipboard's copy says nothing about the primary selection"
        );

        offers.record(SelectionTarget::Primary, Some(mimes(&["UTF8_STRING"])));
        assert_eq!(
            offers.of(SelectionTarget::Primary),
            Some(&mimes(&["UTF8_STRING"])[..])
        );
        assert_eq!(
            offers.of(SelectionTarget::Clipboard),
            Some(&mimes(&["text/plain"])[..]),
            "and the other way round"
        );

        // A selection given up is not offered at all: a server told about a
        // copy nobody is holding any more would answer an X paste with
        // nothing.
        offers.record(SelectionTarget::Clipboard, None);
        assert_eq!(offers.of(SelectionTarget::Clipboard), None);
        assert_eq!(
            offers.of(SelectionTarget::Primary),
            Some(&mimes(&["UTF8_STRING"])[..])
        );
    }

    /// Only what the compositor can serve is said again to a new window
    /// manager. A Wayland client's source and the history are both there to be
    /// asked; an X client's selection is not, because its bytes live in the X
    /// connection the fresh XWM has no owner on.
    #[test]
    fn only_the_offers_the_compositor_can_serve_are_said_again() {
        assert!(announceable(Holder::Client));
        assert!(announceable(Holder::History));
        assert!(!announceable(Holder::Xwayland));
    }

    /// And the replay is actually made: the Xwayland `Ready` handler stores the
    /// window manager and then announces what was recorded before it, which is
    /// the call that turns the record into a pasteable X11 selection.
    #[test]
    fn xwayland_becoming_ready_replays_the_offer() {
        let state = include_str!("../state.rs");
        let start = state
            .find("XWaylandEvent::Ready")
            .expect("the Xwayland ready handler");
        let end = state[start..]
            .find("XWaylandEvent::Error")
            .expect("the next arm of the same match");
        let body = &state[start..start + end];

        let stored = body
            .find("state.xwm = Some(wm)")
            .expect("the window manager is stored when the server is ready");
        let announced = body
            .find("announce_selection_to_xwayland()")
            .expect("and the selection nobody could hear about yet is said again");
        assert!(
            stored < announced,
            "the replay needs the window manager that was just stored"
        );
    }
}
