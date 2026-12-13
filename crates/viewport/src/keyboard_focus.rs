// SPDX-License-Identifier: GPL-3.0-or-later
//
// What can hold the keyboard.
//
// A Wayland surface is told it has the keyboard by being sent
// `wl_keyboard.enter`. An X11 window is not: the X server has its own idea of
// which window the keyboard belongs to, and a window manager has to say so
// with `SetInputFocus`. Smithay puts that call in `KeyboardTarget for
// X11Surface`, which only ever runs if an `X11Surface` can *be* the seat's
// keyboard focus.
//
// With `type KeyboardFocus = WlSurface` it never can. The X11 window's Wayland
// surface gets the enter event, so a toolkit that only reads Wayland is happy,
// and the X server is left at `PointerRoot` — keystrokes are delivered to
// whatever window the cursor happens to be over, and no window is ever told it
// is focused.
//
// A game notices. Minecraft asks for the pointer only once it believes its
// window has focus, so under `PointerRoot` it never grabs, never asks for a
// pointer lock, and never turns the camera — while WASD still works, because
// keys follow the cursor, and clicks still work, because those follow the
// cursor too. Every symptom except the one that matters looks fine.

use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};
use smithay::input::Seat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Serial};
use smithay::wayland::seat::WaylandFocus;
use smithay::xwayland::xwm::{WmInputModel, WmWindowType};
use smithay::xwayland::X11Surface;

use crate::state::ViewportState;

/// The keyboard's focus: a Wayland surface, or an X11 window.
///
/// Both, rather than the surface alone, because an X11 window needs the X
/// server told as well — see the note at the top of this file.
// Boxed X11 arm: an `X11Surface` is far larger than a `WlSurface`, and this
// enum is stored and cloned on every focus change.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocus {
    /// An ordinary Wayland client's surface: a toplevel, a layer surface, a
    /// popup, or the lock screen.
    Wayland(WlSurface),
    /// A window under Xwayland, which owns a Wayland surface too but has to be
    /// focused through the X server to count as focused.
    ///
    /// The surface is carried alongside rather than looked up on demand, so
    /// that every focus has one. Smithay's popup grabs require the keyboard
    /// focus to convert into a pointer focus infallibly, and a variant that
    /// might have no surface could not.
    X11(Box<X11Focus>),
}

/// An X11 window and the surface it draws through.
#[derive(Debug, Clone, PartialEq)]
pub struct X11Focus {
    /// The X11 window, which is what tells the X server about focus.
    pub window: X11Surface,
    /// The Wayland surface it draws through.
    pub surface: WlSurface,
}

/// What an X11 window may hold the keyboard as.
///
/// Two facts decide it, and neither is something the window registry can
/// answer: whether the window is override-redirect (the manager never placed
/// it, so it is no view) and whether it expects keystrokes at all (ICCCM's
/// input model, plus the one type that says the opposite outright).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X11Keyboard {
    /// A window the manager placed: a view, and a view may always hold the
    /// keyboard.
    View,
    /// An override-redirect window that expects keyboard input — a menu.
    ///
    /// It may be handed the keyboard by the user's press on it, and nothing
    /// else resolves focus to it: it is in the `Space` but is no view, so a
    /// focus on it leaves the shell with no focused view and takes the keys
    /// from the window it belongs to.
    Popup,
    /// An override-redirect window that does not expect keyboard input — a
    /// tooltip, a splash, a dock. It never holds the keyboard.
    Never,
}

impl X11Keyboard {
    /// Classify an X11 window from the facts the answer depends on.
    ///
    /// [`WmInputModel::None`] is the client saying it never expects keyboard
    /// input, which is exactly the tooltip case the menu path must not serve.
    /// A window typed as a tooltip says the same thing even when its hints
    /// leave the default in place; honouring the type there is what keeps a
    /// tooltip from stealing the keyboard it never asked for.
    pub fn classify(
        override_redirect: bool,
        window_type: Option<WmWindowType>,
        input_model: WmInputModel,
    ) -> Self {
        if !override_redirect {
            return X11Keyboard::View;
        }
        if window_type == Some(WmWindowType::Tooltip) || input_model == WmInputModel::None {
            X11Keyboard::Never
        } else {
            X11Keyboard::Popup
        }
    }

    /// Classify a live X11 window.
    fn of(window: &X11Surface) -> Self {
        Self::classify(
            window.is_override_redirect(),
            window.window_type(),
            window.input_model(),
        )
    }

    /// Whether the generic window path (`KeyboardFocus::for_window`) answers
    /// for this window: a view, and only a view.
    pub fn resolved_by_window(self) -> bool {
        self == X11Keyboard::View
    }

    /// Whether a press on the window (`KeyboardFocus::for_popup`) answers for
    /// it: a menu that asks, and nothing else.
    pub fn resolved_by_press(self) -> bool {
        self == X11Keyboard::Popup
    }
}

impl KeyboardFocus {
    /// Focus for an X11 window, if it has a surface to focus yet.
    ///
    /// A window that has been created but has not associated a surface has
    /// nothing to give the keyboard to; the caller leaves focus where it is.
    pub fn x11(window: &X11Surface) -> Option<Self> {
        window.wl_surface().map(|surface| {
            KeyboardFocus::X11(Box::new(X11Focus {
                window: window.clone(),
                surface,
            }))
        })
    }

    /// Focus for a window, of whichever kind it turns out to be.
    ///
    /// The distinction is not cosmetic: `Window::toplevel()` is `None` for an
    /// X11 window, so a call site that reaches for the toplevel's surface
    /// focuses nothing at all when the window came from Xwayland.
    ///
    /// An override-redirect X11 window is deliberately not answered for. It
    /// sits in the `Space` but is no view: the shell never laid it out and no
    /// view id names it, so answering for one handed a click on an X11 menu
    /// the keyboard, deactivated the window the menu belonged to and told the
    /// shell no view was focused. The one place such a window may be focused
    /// is [`Self::for_popup`], on the user's press on it.
    pub fn for_window(window: &smithay::desktop::Window) -> Option<Self> {
        if let Some(x11) = window.x11_surface() {
            if !X11Keyboard::of(x11).resolved_by_window() {
                return None;
            }
            return Self::x11(x11);
        }
        window
            .toplevel()
            .map(|toplevel| KeyboardFocus::Wayland(toplevel.wl_surface().clone()))
    }

    /// Focus for an override-redirect X11 window, if that window asks for it.
    ///
    /// An X11 menu takes the keyboard and closes when it loses it, so left
    /// unfocused it sits there inert — the menu appears and nothing in it can
    /// be used. Handing it the keyboard is therefore right, but only on the
    /// user's press on it, and only for a window that expects keystrokes at
    /// all: a tooltip must not steal the keyboard from the window under it.
    /// Both conditions are [`X11Keyboard`]'s.
    pub fn for_popup(window: &smithay::desktop::Window) -> Option<Self> {
        let x11 = window.x11_surface()?;
        if !X11Keyboard::of(x11).resolved_by_press() {
            return None;
        }
        Self::x11(x11)
    }

    /// The Wayland surface behind this focus, whichever kind it is.
    pub fn surface(&self) -> &WlSurface {
        match self {
            KeyboardFocus::Wayland(surface) => surface,
            KeyboardFocus::X11(x11) => &x11.surface,
        }
    }

    /// Whether this focus is that surface, whichever kind it is.
    ///
    /// Call sites compare against a `WlSurface` because that is what the rest
    /// of the compositor tracks; an X11 focus answers for its own surface.
    pub fn is_surface(&self, other: &WlSurface) -> bool {
        self.surface() == other
    }

    /// What the keyboard should hold after `gone` disappears.
    ///
    /// `current` is what the seat names now and `live` everything that could
    /// hold the keyboard afterwards, the front of the desk first. An X11 focus
    /// answers for a surface, so the comparison is by surface and not by value:
    /// a window whose X server focus has to be given back is still "the one
    /// that went away" when its Wayland surface is what died.
    ///
    /// See [`focus_successor`] for the rules; this is that policy with the
    /// surface comparison already applied.
    pub fn successor(
        current: Option<&KeyboardFocus>,
        gone: &WlSurface,
        live: &[KeyboardFocus],
    ) -> Successor<KeyboardFocus> {
        let current_gone = current.is_some_and(|focus| focus.is_surface(gone));
        focus_successor(current, current_gone, live)
    }
}

/// What the keyboard does when the surface holding it goes away.
///
/// A focus is installed by `set_focus`, and nothing reinstalls it when the
/// focused surface dies: the seat goes on naming a surface that can no longer
/// be sent `wl_keyboard.enter`, and every keystroke after it is dropped until
/// something unrelated moves the focus — on a desktop, a click. That is the
/// dangling focus this decision exists to prevent, and it is not one case: a
/// closed toplevel, a menu whose grab died with it, and a window left behind by
/// a workspace switch all ask the same question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Successor<T> {
    /// Nothing to do: the focus is still standing, or nothing had it.
    Keep,
    /// Hand the keyboard to this one, which is alive and still on the desk.
    To(T),
    /// Nothing is left to hold it; the seat should hold no focus at all.
    Clear,
}

/// The focus to install after a surface goes away.
///
/// `current` is what the seat holds now, `current_gone` whether that is the
/// surface being removed, and `live` everything that can take the keyboard
/// afterwards, the front of the desk first. The rules, in order:
///
/// 1. A focus nobody lost stays lost: no current focus, no change. A surface
///    disappearing is not a reason to hand the keyboard to something that never
///    had it, and this is also what makes a second teardown of the same surface
///    a no-op instead of a focus change.
/// 2. A focus that outlived the destroy is kept, even when the front of the
///    desk is another window. A menu closing must not take the keys from the
///    window under it.
/// 3. A focus that fell away — the surface died, or it is no longer part of the
///    desk being looked at — is replaced by the front of `live`. That is the
///    window a menu was opened from, and the top window of the workspace
///    switched to.
/// 4. Nothing left to hand it to: the seat holds nothing, rather than a dead
///    surface it would go on naming.
///
/// The surface being removed is skipped even if a caller left it in `live`: a
/// focus handed back to the thing that just died is the same dangling focus,
/// only harder to see.
pub fn focus_successor<T: Clone + PartialEq>(
    current: Option<&T>,
    current_gone: bool,
    live: &[T],
) -> Successor<T> {
    let Some(current) = current else {
        return Successor::Keep;
    };
    if !current_gone && live.contains(current) {
        return Successor::Keep;
    }
    match live
        .iter()
        .find(|candidate| **candidate != *current)
        .cloned()
    {
        Some(candidate) => Successor::To(candidate),
        None => Successor::Clear,
    }
}

impl From<WlSurface> for KeyboardFocus {
    fn from(surface: WlSurface) -> Self {
        KeyboardFocus::Wayland(surface)
    }
}

/// Required by smithay's popup grabs, which turn the keyboard focus into a
/// pointer focus. Total, which is why the X11 variant carries its surface.
impl From<KeyboardFocus> for WlSurface {
    fn from(focus: KeyboardFocus) -> Self {
        match focus {
            KeyboardFocus::Wayland(surface) => surface,
            KeyboardFocus::X11(x11) => x11.surface,
        }
    }
}

/// Required by `PopupKeyboardGrab`, which hands focus to a popup by kind.
impl From<smithay::desktop::PopupKind> for KeyboardFocus {
    fn from(popup: smithay::desktop::PopupKind) -> Self {
        KeyboardFocus::Wayland(popup.wl_surface().clone())
    }
}

impl IsAlive for KeyboardFocus {
    fn alive(&self) -> bool {
        match self {
            KeyboardFocus::Wayland(surface) => surface.alive(),
            KeyboardFocus::X11(x11) => x11.window.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocus {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        match self {
            KeyboardFocus::Wayland(surface) => Some(std::borrow::Cow::Borrowed(surface)),
            KeyboardFocus::X11(x11) => Some(std::borrow::Cow::Borrowed(&x11.surface)),
        }
    }
}

/// Pure delegation. The point of the enum is which arm is taken, not what
/// either arm does: `X11Surface`'s own implementation is the one that calls
/// `SetInputFocus`, and `WlSurface`'s is the one that sends `wl_keyboard`
/// events. Both are smithay's.
impl KeyboardTarget<ViewportState> for KeyboardFocus {
    fn enter(
        &self,
        seat: &Seat<ViewportState>,
        data: &mut ViewportState,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            KeyboardFocus::Wayland(surface) => {
                KeyboardTarget::enter(surface, seat, data, keys, serial)
            }
            KeyboardFocus::X11(x11) => KeyboardTarget::enter(&x11.window, seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<ViewportState>, data: &mut ViewportState, serial: Serial) {
        match self {
            KeyboardFocus::Wayland(surface) => KeyboardTarget::leave(surface, seat, data, serial),
            KeyboardFocus::X11(x11) => KeyboardTarget::leave(&x11.window, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<ViewportState>,
        data: &mut ViewportState,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: smithay::backend::input::InputTime,
    ) {
        match self {
            KeyboardFocus::Wayland(surface) => {
                KeyboardTarget::key(surface, seat, data, key, state, serial, time)
            }
            KeyboardFocus::X11(x11) => {
                KeyboardTarget::key(&x11.window, seat, data, key, state, serial, time)
            }
        }
    }

    fn key_repeat(
        &self,
        seat: &Seat<ViewportState>,
        data: &mut ViewportState,
        key: KeysymHandle<'_>,
        serial: Serial,
        time: smithay::backend::input::InputTime,
    ) {
        match self {
            KeyboardFocus::Wayland(surface) => {
                KeyboardTarget::key_repeat(surface, seat, data, key, serial, time)
            }
            KeyboardFocus::X11(x11) => {
                KeyboardTarget::key_repeat(&x11.window, seat, data, key, serial, time)
            }
        }
    }

    fn modifiers(
        &self,
        seat: &Seat<ViewportState>,
        data: &mut ViewportState,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            KeyboardFocus::Wayland(surface) => {
                KeyboardTarget::modifiers(surface, seat, data, modifiers, serial)
            }
            KeyboardFocus::X11(x11) => {
                KeyboardTarget::modifiers(&x11.window, seat, data, modifiers, serial)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{focus_successor, Successor, X11Keyboard};
    use smithay::xwayland::xwm::{WmInputModel, WmWindowType};

    #[test]
    fn keyboard_focus_managed_x11_window_is_a_view() {
        // Placed by the manager: the ordinary case, and the only one the
        // generic path answers for.
        let role = X11Keyboard::classify(false, None, WmInputModel::Passive);
        assert_eq!(role, X11Keyboard::View);
        assert!(role.resolved_by_window());
        assert!(!role.resolved_by_press());
    }

    #[test]
    fn keyboard_focus_override_redirect_window_is_not_resolved_by_the_window_path() {
        // The finding: an X11 menu is in the Space but is no view, so a click
        // on it must not answer with a focus — that deactivated the window
        // the menu belonged to and told the shell no view was focused.
        let role =
            X11Keyboard::classify(true, Some(WmWindowType::Menu), WmInputModel::LocallyActive);
        assert_eq!(role, X11Keyboard::Popup);
        assert!(
            !role.resolved_by_window(),
            "an override-redirect menu must never be the keyboard focus by way of for_window"
        );
    }

    #[test]
    fn keyboard_focus_menu_that_asks_may_take_the_keyboard_on_a_press() {
        // The other half: left unfocused an X11 menu is inert, so the press
        // on it is the one path that hands it the keyboard.
        for (window_type, input_model) in [
            (Some(WmWindowType::Menu), WmInputModel::LocallyActive),
            (
                Some(WmWindowType::DropdownMenu),
                WmInputModel::GloballyActive,
            ),
            (Some(WmWindowType::PopupMenu), WmInputModel::Passive),
            (None, WmInputModel::Passive),
        ] {
            let role = X11Keyboard::classify(true, window_type, input_model);
            assert_eq!(
                role,
                X11Keyboard::Popup,
                "{window_type:?} with {input_model:?} should ask for the keyboard"
            );
            assert!(role.resolved_by_press());
            assert!(!role.resolved_by_window());
        }
    }

    #[test]
    fn keyboard_focus_tooltip_never_takes_the_keyboard() {
        // A tooltip is override-redirect and its hints usually leave the
        // default in place, so the type is what says it wants no keys.
        let role = X11Keyboard::classify(true, Some(WmWindowType::Tooltip), WmInputModel::Passive);
        assert_eq!(role, X11Keyboard::Never);
        assert!(!role.resolved_by_press());
        assert!(!role.resolved_by_window());
    }

    #[test]
    fn keyboard_focus_popup_that_expects_no_keys_never_takes_them() {
        // ICCCM's own "this client never expects keyboard input" — whatever
        // the window is typed as.
        for window_type in [Some(WmWindowType::Menu), Some(WmWindowType::Utility), None] {
            let role = X11Keyboard::classify(true, window_type, WmInputModel::None);
            assert_eq!(role, X11Keyboard::Never, "{window_type:?}");
            assert!(!role.resolved_by_press());
        }
    }

    /// Window ids stand in for `KeyboardFocus` values. The policy only ever
    /// compares them, so a number answers the same questions a surface does,
    /// and the tests need no display to build one — a `KeyboardFocus` cannot be
    /// made without a live surface and an X window.
    const FRONT: u32 = 5;
    const UNDER: u32 = 4;

    #[test]
    fn keyboard_focus_toplevel_destroy_moves_to_the_front_of_the_desk() {
        // The focused window closed; two are left, and the top one takes it.
        assert_eq!(
            focus_successor(Some(&2), true, &[FRONT, UNDER]),
            Successor::To(FRONT)
        );
    }

    #[test]
    fn keyboard_focus_toplevel_destroy_last_window_clears_the_seat() {
        // A dead surface is worse than none: the seat would go on naming one
        // that can never be sent an enter.
        assert_eq!(focus_successor(Some(&2), true, &[]), Successor::Clear);
    }

    #[test]
    fn keyboard_focus_toplevel_destroy_of_an_unfocused_window_changes_nothing() {
        // A window closing in the background must not take the keys from the
        // window that has them.
        assert_eq!(
            focus_successor(Some(&3), false, &[FRONT, 3, UNDER]),
            Successor::Keep
        );
    }

    #[test]
    fn keyboard_focus_popup_grab_teardown_gives_the_keyboard_back_to_the_root() {
        // A menu held the grab, and the seat named the menu. It dies; the
        // window it was opened from is the front of what is left.
        assert_eq!(focus_successor(Some(&9), true, &[1, 2]), Successor::To(1));
    }

    #[test]
    fn keyboard_focus_popup_teardown_leaves_a_focus_that_outlived_it_alone() {
        // A menu with no grab, or a grab already answered by Escape: the menu
        // dies, the window under it keeps the keys.
        assert_eq!(focus_successor(Some(&1), false, &[1, 2]), Successor::Keep);
    }

    #[test]
    fn keyboard_focus_workspace_switch_keeps_a_focus_that_came_with_it() {
        // The focused window is still on the desk that was switched to, if not
        // at its front: it keeps the keys.
        assert_eq!(
            focus_successor(Some(&7), false, &[FRONT, 7, UNDER]),
            Successor::Keep
        );
    }

    #[test]
    fn keyboard_focus_workspace_switch_moves_off_a_window_left_behind() {
        // Still alive, but not on this desk: a focus on it would be keys sent
        // to a window the user cannot see.
        assert_eq!(focus_successor(Some(&3), false, &[7, 8]), Successor::To(7));
    }

    #[test]
    fn keyboard_focus_workspace_switch_to_an_empty_desk_clears() {
        assert_eq!(focus_successor(Some(&3), false, &[]), Successor::Clear);
    }

    #[test]
    fn keyboard_focus_double_destroy_keeps_the_focus_it_already_transferred() {
        // The first report of the destroy hands the keyboard to the survivor.
        assert_eq!(
            focus_successor(Some(&2), true, &[FRONT, UNDER]),
            Successor::To(FRONT)
        );
        // The second report of the same destroy finds the focus on the
        // survivor, not on the dead surface, and must not take it away again.
        assert_eq!(
            focus_successor(Some(&FRONT), false, &[FRONT, UNDER]),
            Successor::Keep
        );
        // And a report that arrives with no focus at all changes nothing.
        assert_eq!(focus_successor::<u32>(None, true, &[]), Successor::Keep);
    }

    #[test]
    fn keyboard_focus_double_destroy_does_not_hand_the_keys_back_to_the_dead_surface() {
        // A caller that tore down twice without dropping the window from the
        // desk still gets a live focus, never the one that just died.
        assert_eq!(
            focus_successor(Some(&2), true, &[2, FRONT]),
            Successor::To(FRONT)
        );
        // And a dead focus with nothing else on the desk is cleared, not kept.
        assert_eq!(focus_successor(Some(&2), true, &[2]), Successor::Clear);
    }

    #[test]
    fn keyboard_focus_destroy_never_invents_a_focus() {
        // The seat held nothing when the surface went away: taking the keyboard
        // for a window that never had it is focus stealing, not repair.
        assert_eq!(
            focus_successor::<u32>(None, false, &[FRONT, UNDER]),
            Successor::Keep
        );
        assert_eq!(
            focus_successor::<u32>(None, true, &[FRONT]),
            Successor::Keep
        );
    }
}
