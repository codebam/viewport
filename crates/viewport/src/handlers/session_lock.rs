// SPDX-License-Identifier: GPL-3.0-or-later
//
// ext-session-lock-v1. Ports src/session_lock.c.
//
// A locker is not a window and not a layer surface. It is one surface per
// output, drawn over everything, and while it is up nothing else may be seen
// or typed into — that is the protocol's whole guarantee, and it is the
// compositor's to keep rather than the shell's. The shell is a web page; a
// lock screen that a page could paint over would not be a lock screen.
//
// The other half of the guarantee is what happens when the locker dies. The
// session stays locked: the surfaces go, the screen shows nothing, and the
// only way out is another locker taking over. Unlocking on a crash would make
// killing the locker the way past it.

use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::Error as SessionLockError;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::Resource as _;
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::session_lock::{
    LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
};

use crate::state::ViewportState;

/// Whether one locked output is actually drawing something.
///
/// A `LockSurface` exists from the moment the locker calls
/// `get_lock_surface`, which is before it has a buffer. An alive but empty
/// surface is the hung-locker case: the screen is black, and the protocol
/// says another locker may take over exactly then. Counting the resource
/// instead of the pixels made a hung locker look like a drawn one and left
/// the session with no way in — so the test is a committed buffer.
fn lock_surface_is_drawing(lock: &LockSurface) -> bool {
    use smithay::utils::IsAlive as _;

    lock_surface_drawing(
        lock.wl_surface().alive(),
        smithay::backend::renderer::utils::with_renderer_surface_state(
            lock.wl_surface(),
            |state| state.buffer().is_some(),
        )
        .unwrap_or(false),
    )
}

/// The decision above, split from the Wayland handles so it can be tested.
fn lock_surface_drawing(alive: bool, has_buffer: bool) -> bool {
    alive && has_buffer
}

/// Whether a lock surface belongs to the lock this compositor accepted.
///
/// Smithay hands `new_surface` every lock object a client made, including
/// lockers that lost the race; matching the surface to the accepted
/// `ExtSessionLockV1` is what the trait documentation requires. Trusting the
/// output name alone let a superseded locker replace the accepted locker's
/// surface under that key and take the keyboard. Generic so the decision is
/// unit-testable without a Wayland display.
fn surface_lock_matches<T: PartialEq>(accepted: Option<&T>, surface_lock: &T) -> bool {
    accepted == Some(surface_lock)
}

impl SessionLockHandler for ViewportState {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        // A second locker over a working one is refused.
        //
        // Smithay grants every `lock` request — it builds a fresh lock object
        // with its own status flag and calls this, on the assumption that the
        // compositor decides — so nothing below this refuses it for us. Taking
        // it clears `lock_surfaces` a few lines down, which drops the surfaces
        // of the locker that is *still running and still drawing*: two clients
        // then own one screen, only the newer one is rendered, and unlocking
        // the one you can see leaves the other holding a lock nothing can
        // reach. That is a session that stays locked after a correct password,
        // showing the clear colour and no way back.
        if self.locked && self.lock_screen_is_drawing() {
            tracing::warn!(
                "a locker asked for a session that another locker is already \
                 drawing; refusing it. Dropping the request tells that client \
                 `finished`, which is what it is waiting to hear."
            );
            // Dropped rather than confirmed: `SessionLocker::drop` sends
            // `finished`, and swaylock exits on it.
            return;
        }

        // A new lock is a new generation. A PAM verdict still in flight for a
        // built-in attempt, and every `session.*` message a page sent for the
        // lock this replaces, then name a lock that is over. The bump has to
        // come after the refusal above: `lock_screen_is_drawing` compares the
        // generation too, and bumping first would make a working shell lock
        // screen look dead and let this locker take over.
        // Remember whether the built-in screen held the session before this
        // takeover, for the dismissal below: `lock_shell_drawn` alone cannot
        // say so, because a shell that hung before it announced its frame
        // left that `None` while its lock overlay was still up in the page.
        let shell_had_lock = self.locked && self.lock_owned_by_shell;
        self.lock_generation = self.lock_generation.wrapping_add(1);
        // The shell is not the lock screen any more, whatever it was before
        // this line. The gates in `state/lock_power.rs` read this, so focus,
        // `session.lock.drawn`, `session.unlock` and PAM verdicts all stop
        // belonging to the shell at once.
        self.lock_owned_by_shell = false;
        self.finish_accepted_lock();
        self.accepted_lock = Some(confirmation.ext_session_lock().clone());

        tracing::info!("session locked");
        self.cancel_gesture();
        self.locked = true;
        self.release_held_keys();
        self.pending_click.clear();
        self.shell_grabbed_buttons.clear();
        self.input_bookkeeping.clear_suppressed_buttons();
        self.suspend_input_capture();
        // A popup's keyboard grab ignores a later `set_focus`, so the lock
        // has to take it down before the locker can be typed into. An open
        // portal chooser goes at the same time: it would otherwise sit
        // hidden behind the lock screen and eat its password, and its own
        // cancel path cannot put focus back while `locked` is set.
        self.release_input_grabs();
        self.cancel_screencast_pick();
        self.locked_at = Some(std::time::Instant::now());
        self.lock_warned = false;
        self.lock_surfaces.clear();
        // A lock is a state change the idle tick now refreshes conditionally;
        // settle the inhibitor answer with it so the notifier state cannot
        // lag a hold that was taken or dropped around the lock.
        self.refresh_idle_inhibit();
        // Whatever the shell was drawing, it is not the lock screen any more.
        //
        // Reached where the built-in screen is up and not drawing — a shell
        // that hung or died — which is the case a locker is *meant* to be able
        // to take over, and the refusal above already turned away the case
        // where it is drawing. Dropping it here stops the shell's next frame
        // from being drawn over the locker that has just taken the session,
        // and tells the page to put its own lock screen away. Ownership is
        // asked as well as the drawn record: a page that hung after putting
        // its overlay up but before announcing a painted frame has no drawn
        // record, and gating the dismissal on that record alone left its
        // overlay in place over the unlocked session once this locker let
        // go — a desktop nobody could click.
        if self.lock_shell_drawn.take().is_some() || shell_had_lock {
            self.notify(&viewport_ipc::Event::SessionUnlock);
        }
        self.lock_attempt = None;

        // Keyboard focus goes nowhere until a lock surface arrives and takes
        // it. Leaving it where it was would let the previously focused window
        // keep receiving keys behind the lock screen.
        if let Some(keyboard) = self.seat.get_keyboard() {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, None, serial);
        }

        // The pointer is in the same position as the keyboard was, and a
        // window holding it captured (`zwp_pointer_constraints_v1`) is in a
        // worse one: `refresh_pointer_focus` will not re-aim a captured
        // pointer, so without ending the capture first the leave this lock
        // needs is never sent and the window keeps a lock over a desk it can
        // no longer see. End any capture, then recompute the focus — while
        // locked that answers with nothing (or the shell's own lock screen),
        // which is what sends the leave.
        self.release_any_capture();
        let _ = self.refresh_pointer_focus();

        // Confirmed only once nothing else can be seen, which is what the
        // client waits for before it will show anything of its own.
        confirmation.lock();
        self.needs_render = true;
    }

    fn unlock(&mut self) {
        if self.lock_owned_by_shell {
            // An external lock is calling unlock while this compositor's own
            // shell screen owns the session. Smithay has already marked the
            // external lock unlocked, but that locker did not own what is on
            // screen: this is the shape left when a locker held the session
            // without drawing and the built-in screen took it over. Clearing
            // the lock here would let that locker dismiss a screen it does not
            // own; instead the session stays locked and is unlocked by the
            // password the screen actually asks for.
            tracing::warn!(
                "ignoring an external unlock while the built-in lock screen owns the session"
            );
            return;
        }
        tracing::info!("session unlocked");
        self.locked = false;
        self.lock_owned_by_shell = false;
        self.accepted_lock = None;
        self.locked_at = None;
        self.lock_surfaces.clear();
        // The page is told unconditionally, and the shell's handler for it
        // is idempotent — putting away a lock screen that is not up is a
        // no-op there. Gating it on `lock_shell_drawn` was the hole: that
        // record is only set once the page has announced a painted frame,
        // so a page that hung with its overlay up (and the takeover in
        // `lock` already consumed whatever record there was) never got told
        // and reappeared over the unlocked desk with a lock screen nobody
        // could click. It will not normally have a lock screen up when an
        // external locker unlocks — the two do not run together — but it
        // does after a takeover of a built-in lock that had stopped drawing,
        // and a page left holding one over an unlocked session is a desktop
        // nobody can click.
        self.lock_shell_drawn = None;
        self.notify(&viewport_ipc::Event::SessionUnlock);
        self.lock_attempt = None;
        // A lock is a state change the idle tick now refreshes conditionally;
        // settle the inhibitor answer with it, as `lock` does, so a hold
        // taken or dropped around the lock cannot lag the notifier state.
        self.refresh_idle_inhibit();
        // The pointer's focus was recomputed to nothing (or the shell) when
        // the lock took the session; put it back on whatever is under it now
        // that the desk is visible again, or the next click goes wherever the
        // pre-lock motion said until the hand moves.
        let _ = self.refresh_pointer_focus();
        self.needs_render = true;
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        // Smithay checks pending and current buffer state before calling us,
        // but a commit on a surface with no role yet can leave both empty by
        // this point. The pre-commit marker is the missing third fact: this
        // surface already constructed itself, so the lock role must refuse it.
        if super::compositor::surface_has_committed_buffer(surface.wl_surface()) {
            surface.ext_session_lock().post_error(
                SessionLockError::AlreadyConstructed,
                "Surface has committed a buffer.",
            );
            return;
        }

        // Only the accepted lock's surfaces are ours. Smithay calls this for
        // every lock object a client made, including a locker that lost the
        // race to take the session; its surface replacing the accepted one
        // under the output key is a keyboard takeover by a lock screen nobody
        // can see.
        if !surface_lock_matches(self.accepted_lock.as_ref(), surface.ext_session_lock()) {
            tracing::warn!(
                "ignoring a lock surface from an ext-session-lock client that does not \
                 own the session"
            );
            return;
        }

        use smithay::output::Output;

        let Some(output) = Output::from_resource(&output) else {
            // Nothing to size it against, and a lock surface with no size
            // never paints — which is a locked session showing whatever was
            // on screen before, with no way back.
            tracing::error!("a lock surface arrived for an output we do not know");
            return;
        };
        let Some(geometry) = self.space.output_geometry(&output) else {
            tracing::error!(
                "a lock surface arrived for {} which is not mapped",
                output.name()
            );
            return;
        };
        // Smithay checks `duplicate_output` per `WlOutput` resource, so a
        // client that bound the same output global twice can reach here with
        // two lock surfaces for one monitor. Enforce the protocol's
        // one-surface-per-output invariant across distinct `wl_output` globals.
        if self
            .lock_surfaces
            .get(&output.name())
            .is_some_and(|existing| smithay::utils::IsAlive::alive(existing.wl_surface()))
        {
            surface.ext_session_lock().post_error(
                SessionLockError::DuplicateOutput,
                "Output already has a lock surface.",
            );
            return;
        }
        tracing::info!("lock surface on {}", output.name());

        // The whole output, because that is the only size a lock surface may
        // be. It will not paint until it has been told.
        surface.with_pending_state(|state| {
            state.size = Some((geometry.size.w as u32, geometry.size.h as u32).into());
        });
        surface.send_configure();

        self.lock_surfaces.insert(output.name(), surface);
        self.needs_render = true;
    }
}

impl ViewportState {
    /// Tell the lock being replaced that its responsibility is over.
    ///
    /// `SessionLocker::drop` sends `finished` only for a lock refused before
    /// confirmation. A confirmed lock that was not drawing can nevertheless be
    /// superseded, and dropping its resource handle here sends no event: the
    /// old locker would wait forever for somebody to let it exit. Ownership is
    /// already enforced by `accepted_lock` for surfaces and by Smithay's lock
    /// status for unlock, so this event cannot give the old locker the session
    /// back; it just lets it retire.
    pub(crate) fn finish_accepted_lock(&mut self) {
        use smithay::reexports::wayland_server::Resource as _;

        if let Some(lock) = self.accepted_lock.take() {
            if lock.is_alive() {
                lock.finished();
            }
        }
    }

    /// Whether a lock screen is up and on at least one screen.
    ///
    /// The question both refusals ask: a locked session whose locker has gone
    /// is one anybody may take over — that is the documented way out of a
    /// crashed locker, and `check_lock_screen` tells the user to do exactly
    /// that. A locked session that is *drawing* is not, and a second locker
    /// over it is how one ends up unreachable.
    ///
    /// It is also the fail-closed gate for the lock screen this compositor
    /// draws itself, and that is the harder half. The renderer asks this
    /// before it will put a single pixel of the shell's buffer on a locked
    /// screen, and false here is a black screen — which is an acceptable
    /// failure, where the desktop showing through is not.
    ///
    /// For the built-in screen it takes two facts, and neither alone is
    /// enough:
    ///
    /// * The shell has said, naming this lock, that it has painted the lock
    ///   screen. A message alone is not proof of a pixel: a page can send one
    ///   from a handler and then never paint. But a live process is not the
    ///   test either — a page that is running and stuck is exactly the case —
    ///   so something the page has to say is the only way to know it got as
    ///   far as building the thing.
    ///
    /// * *And* a frame from the page running the desktop — the page that
    ///   draws this screen — has landed since it said so. The page sends `drawn`
    ///   from a double `requestAnimationFrame`, which runs strictly after the
    ///   frame the lock screen was rendered into was submitted — so any buffer
    ///   arriving after that message is that frame or a later one, and every
    ///   one of them has the lock screen in it. The frame the page committed
    ///   *before* it was told to lock is the desktop, and drawing that is
    ///   exactly the failure this guard exists to stop: a locked session
    ///   showing the bar, the window titles, and whatever the notification
    ///   centre last had in it.
    ///
    /// Both facts are dropped on anything that could invalidate them — a new
    /// lock, the shell process dying, its toplevel going away — so the answer
    /// after any of those is false until the page has drawn and said so again.
    /// A hung shell never says so, and a dead one cannot; both are black.
    ///
    /// The message is not privileged. Anything that can reach the control
    /// socket can send it, and the generation it names is broadcast rather
    /// than secret. That is deliberate and not a hole worth closing here: the
    /// socket is reachable only by processes already running as this user,
    /// which is a position from which the desktop was readable before the lock
    /// was ever taken. What this guards against is the shell being *broken*,
    /// which is the failure that actually happens.
    pub fn lock_screen_is_drawing(&self) -> bool {
        if self.lock_surfaces.values().any(lock_surface_is_drawing) {
            return true;
        }
        self.lock_owned_by_shell
            && self.lock_shell_drawn.is_some_and(|(lock, frames)| {
                lock == self.lock_generation
                    && crate::state::lock_frame_has_landed(frames, self.shell_desktop_frames)
            })
    }

    /// Forget that the shell had drawn the lock screen.
    ///
    /// Called wherever the page that drew it stops being the page on screen:
    /// its process died, its toplevel went away, it was reloaded. The next
    /// thing rendered on a locked session is then black until the page that
    /// replaced it has drawn a lock screen of its own and said so.
    ///
    /// Separate from the lock itself on purpose. The session stays locked
    /// across every one of those — a shell that crashes must not be a way past
    /// the lock — and only what is *drawn* is withdrawn.
    pub fn forget_lock_screen(&mut self) {
        if self.lock_shell_drawn.take().is_some() {
            tracing::info!(
                "lock: the page that drew the lock screen has gone. The session \
                 stays locked and the screen goes black until something draws \
                 one again."
            );
            self.needs_render = true;
        }
    }

    /// Say so if the session is locked and nothing is drawing a lock screen.
    ///
    /// A locker that exits after taking the lock leaves the session locked
    /// with no way to authenticate — correct by the protocol, and identical to
    /// what the C build does, but from the front it is a black screen that
    /// eats every key. The only ways out are another locker or a VT switch,
    /// and neither is guessable from a screen that says nothing.
    ///
    /// Warned once per lock rather than every tick.
    pub fn check_lock_screen(&mut self) {
        if !self.locked || self.lock_warned {
            return;
        }
        let Some(at) = self.locked_at else {
            return;
        };

        // An idle lock keeps the outputs blanked until input. While they are
        // off the compositor renders nothing, so the "has the shell painted a
        // frame" gate cannot pass — but nothing is on screen to leak either.
        // The check resumes when input wakes the outputs; until then a warning
        // here would be a false alarm about a screen that is deliberately dark.
        if self.udev.as_ref().is_some_and(|udev| udev.blanked) {
            return;
        }

        // A locker that drew and then exited leaves surfaces behind that no
        // longer exist. Keeping them means rendering a dead client and never
        // noticing that nothing is on screen any more.
        use smithay::utils::IsAlive as _;
        let before = self.lock_surfaces.len();
        self.lock_surfaces
            .retain(|_, surface| surface.wl_surface().alive());
        if self.lock_surfaces.len() != before {
            self.needs_render = true;
        }

        if at.elapsed() < std::time::Duration::from_secs(3) {
            return;
        }

        // The built-in screen has no per-output surfaces to count — it is one
        // buffer across the whole layout — so what stands in for "nothing has
        // drawn" is the same gate the renderer asks before it draws any of it.
        //
        // The advice differs too, and that is the point of saying it
        // separately: an external locker that never draws is a program that
        // crashed, and the answer is to run another one. A shell that never
        // draws is the desktop itself, and the answer is `idle.lock_command` —
        // a locker that is not this shell, for a machine whose shell will not
        // paint.
        if self.lock_owned_by_shell {
            if self.lock_screen_is_drawing() {
                return;
            }
            self.lock_warned = true;
            tracing::error!(
                "locked, but the shell has not drawn a lock screen. The session \
                 stays locked — a shell that crashes must not be a way past the \
                 lock — so the way out is Ctrl+Alt+F1..F12 to another VT. Set \
                 idle.lock_command if this machine should lock with a locker of \
                 its own instead."
            );
            return;
        }

        let missing: Vec<String> = self
            .space
            .outputs()
            .map(|output| output.name())
            .filter(|name| {
                self.lock_surfaces
                    .get(name)
                    .is_none_or(|lock| !lock_surface_is_drawing(lock))
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        self.lock_warned = true;
        tracing::error!(
            "locked, but nothing has drawn a lock screen on {}. \
             The locker has probably exited. The session stays locked — that is \
             what the protocol asks for — so the way out is Ctrl+Alt+F1..F12 to \
             another VT, or running another locker against this display.",
            missing.join(", ")
        );
    }

    /// Focus a lock surface, so the locker can be typed into.
    ///
    /// Called when one commits: focusing at `new_surface` would be too early,
    /// since the client has not acknowledged its size and has nothing to show.
    /// Put the keyboard back on whichever screen owns the lock.
    ///
    /// The built-in lock is the shell; an external locker is whichever
    /// `ext-session-lock-v1` surface is present. Used from the key path,
    /// where a client may have installed a focus or a grab after the lock
    /// started and the lock has to win that key before it is delivered.
    pub(crate) fn refocus_lock(&mut self) {
        if !self.locked {
            return;
        }
        // Ownership rather than the configured mode: on a machine configured
        // for the built-in screen an external locker can still be the one
        // holding the session, and its surface is where the key has to go.
        if self.lock_owned_by_shell {
            self.focus_lock_shell();
            return;
        }
        use smithay::utils::IsAlive as _;

        let surface = {
            let candidates: Vec<(&str, bool, bool, _)> = self
                .lock_surfaces
                .iter()
                .map(|(name, lock)| {
                    (
                        name.as_str(),
                        lock.wl_surface().alive(),
                        lock_surface_is_drawing(lock),
                        lock.wl_surface().clone(),
                    )
                })
                .collect();
            pick_lock_surface_index(
                self.active_output.as_deref(),
                candidates
                    .iter()
                    .map(|(name, alive, drawing, _)| (*name, *alive, *drawing)),
            )
            .map(|index| candidates[index].3.clone())
        };
        if let Some(surface) = surface {
            // The key path, not the commit path: `refocus_lock` has already
            // chosen this surface as the one the next key belongs on (the
            // active output's, drawing if any is), so it may take the
            // keyboard from a sibling lock surface. A commit may not — see
            // `focus_lock_surface`.
            self.set_lock_focus(&surface, true);
        }
    }

    /// Focus a lock surface because it committed.
    ///
    /// Called from the commit path for every surface, lock surfaces
    /// included. The first lock surface to commit takes the keyboard; a
    /// sibling on another monitor committing afterwards must not take it
    /// back. With one lock surface per output and every monitor animating
    /// its own surface (a clock, a password field mirrored per screen),
    /// stealing on each commit ping-ponged `enter`/`leave` between monitors
    /// at frame rate and could split one typed password across two lockers'
    /// surfaces. Moving between lock surfaces is `refocus_lock`'s job, on
    /// the key path, where the choice is made deliberately.
    pub fn focus_lock_surface(
        &mut self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        self.set_lock_focus(surface, false);
    }

    fn set_lock_focus(
        &mut self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        force: bool,
    ) {
        if !self.locked {
            return;
        }
        let ours = self
            .lock_surfaces
            .values()
            .any(|lock| lock.wl_surface() == surface);
        if !ours {
            return;
        }
        let focused = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .map(|focus| focus.surface().clone());
        let on_this = focused.as_ref() == Some(surface);
        let on_any_lock = focused.as_ref().is_some_and(|current| {
            self.lock_surfaces
                .values()
                .any(|lock| lock.wl_surface() == current)
        });
        if !lock_focus_should_move(on_this, on_any_lock, force) {
            return;
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, Some(surface.clone().into()), serial);
        }
        self.needs_render = true;
    }
}

/// Whether a lock surface should take the keyboard now.
///
/// Split from the Wayland handles so the rule is testable without a display.
/// `force` is the key path's `refocus_lock`, which has already picked this
/// surface deliberately; the commit path passes `false` and must not steal
/// the keyboard from a sibling lock surface that committed first.
fn lock_focus_should_move(on_this: bool, on_any_lock: bool, force: bool) -> bool {
    !on_this && (force || !on_any_lock)
}

/// Choose which lock surface receives keyboard focus during `refocus_lock`.
///
/// Prefers a live drawing surface on the active output, then any live drawing
/// surface, then a live surface on the active output, then any live surface.
/// Dead surfaces are never selected.
fn pick_lock_surface_index<'a>(
    active_output: Option<&str>,
    candidates: impl IntoIterator<Item = (&'a str, bool, bool)>,
) -> Option<usize> {
    candidates
        .into_iter()
        .enumerate()
        .filter(|(_, (_, alive, _))| *alive)
        .max_by_key(|(_, (name, _, drawing))| (*drawing, active_output == Some(*name)))
        .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::{
        lock_focus_should_move, lock_surface_drawing, pick_lock_surface_index, surface_lock_matches,
    };

    /// An alive locker that never committed a buffer is not drawing: that is
    /// what lets a takeover rescue a hung locker, and what makes
    /// `check_lock_screen` say so.
    #[test]
    fn an_empty_lock_surface_is_not_drawing() {
        assert!(lock_surface_drawing(true, true));
        assert!(!lock_surface_drawing(true, false));
        assert!(!lock_surface_drawing(false, true));
        assert!(!lock_surface_drawing(false, false));
    }

    /// A superseded locker's `new_surface` must not become ours: its surface
    /// under the output key can take the keyboard from the accepted locker.
    #[test]
    fn only_the_accepted_lockers_surfaces_are_ours() {
        assert!(surface_lock_matches(Some(&7u64), &7));
        assert!(!surface_lock_matches(Some(&7u64), &8));
        assert!(
            !surface_lock_matches(None, &7),
            "with no accepted locker there is no surface of ours"
        );
    }

    /// A committing lock surface takes the keyboard only when no lock
    /// surface holds it yet: on a multi-monitor lock every surface commits
    /// every frame, and letting each one steal focus in turn ping-ponged
    /// enter/leave between monitors. The key path forces the move to the
    /// surface it picked, but never re-focuses the surface that has it.
    #[test]
    fn a_commit_must_not_steal_focus_from_a_sibling_lock_surface() {
        // Nothing focused: the first commit takes it.
        assert!(lock_focus_should_move(false, false, false));
        // A sibling lock surface holds it: a commit leaves it alone.
        assert!(!lock_focus_should_move(false, true, false));
        // This surface already holds it: no-op either way.
        assert!(!lock_focus_should_move(true, true, false));
        assert!(!lock_focus_should_move(true, true, true));
        // The key path may move it to the surface it chose.
        assert!(lock_focus_should_move(false, true, true));
    }

    #[test]
    fn refocus_lock_prefers_live_drawing_surface_on_active_output() {
        // Dead surfaces are never focused even if they are on the active output.
        assert_eq!(
            pick_lock_surface_index(Some("DP-1"), [("DP-1", false, true), ("DP-2", true, false)]),
            Some(1)
        );
        // Drawing beats non-drawing even across outputs.
        assert_eq!(
            pick_lock_surface_index(Some("DP-1"), [("DP-1", true, false), ("DP-2", true, true)]),
            Some(1)
        );
        // Between two drawing surfaces, the active output wins.
        assert_eq!(
            pick_lock_surface_index(Some("DP-2"), [("DP-1", true, true), ("DP-2", true, true)]),
            Some(1)
        );
        // No live surfaces -> None.
        assert_eq!(
            pick_lock_surface_index(Some("DP-1"), [("DP-1", false, false)]),
            None
        );
    }
}
