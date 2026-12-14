// SPDX-License-Identifier: GPL-3.0-or-later
//
// Power snapshots, lid policy, locking, unlocking and blanking.

use super::*;

impl ViewportState {
    /// A snapshot from the UPower worker: paint the bar, and act on the lid
    /// if it moved.
    pub fn handle_power(&mut self, snapshot: viewport_ipc::event::PowerSnapshot) {
        let closed = snapshot.lid_closed;
        if self.last_lid_closed != Some(closed) {
            self.last_lid_closed = Some(closed);
            if self.lid != crate::power::LidAction::Ignore {
                if closed {
                    self.apply_lid_close();
                } else {
                    self.set_outputs_enabled(true);
                }
            }
        }
        /* The snapshot goes to the shell whenever the worker is running —
        a battery widget paints from it, and the lid-only laptop with no
        widget still needs it for its low-battery warnings (bar.js),
        which are driven from `power.update` regardless of what is
        drawn. Gating on the widget alone was what left that machine
        unwarned: the worker ran for the lid policy, but the shell
        never heard about the charge. A disabled worker sends only the
        default (empty) snapshot on its way down, and `refresh`
        coalesces unchanged ones, so a desktop with neither still hears
        nothing. */
        self.notify(&viewport_ipc::Event::PowerUpdate(snapshot));
    }

    /// The lid just closed.
    pub fn apply_lid_close(&mut self) {
        match self.lid {
            crate::power::LidAction::Ignore => {}
            crate::power::LidAction::Lock => self.lock_session(),
            crate::power::LidAction::Blank => self.blank_screens(),
            crate::power::LidAction::Suspend => {
                if let Err(refusal) = self.power.suspend() {
                    // A lid close over an in-flight menu action is the
                    // ordinary way to land here: the machine is already on
                    // its way down from the first call, and the second one
                    // must not queue behind it.
                    tracing::warn!("power: lid suspend refused: {refusal}");
                }
            }
        }
    }

    /// Lock the session, however this machine is configured to.
    ///
    /// The one answer to what locking means, and every way of asking for it
    /// comes through here: the idle deadline, the `lock` and `lock+blank`
    /// bindings, the lid action, and the power menu's Lock row over
    /// `session.lock`. That was
    /// already the property this function was written for
    /// (`src/binding.c:614`); it matters more now that there are two things it
    /// can mean. Which one is `self.lock_mode`, worked out once per config
    /// load — see `crate::lock::Mode`.
    pub fn lock_session(&mut self) {
        // Not over a locker that is already up.
        //
        // The lock handler refuses the second lock, but by then a whole second
        // locker has been started, has authenticated nobody, and is waiting to
        // be told `finished`. Cheaper and quieter to not run it: the idle
        // deadline fires on a session somebody locked by hand five minutes
        // earlier, which is how two swaylocks ended up on one screen.
        //
        // A locked session with no locker drawing is *not* this, and is left
        // alone deliberately — running another locker against it is the way
        // out of a locker that crashed, and `check_lock_screen` says so.
        // Whether this lock should leave the outputs blanked when its delay
        // runs out. The idle deadline and the `lock+blank` binding set it; the
        // other manual locks leave it false. Consumed here so a request that
        // finds a lock already in progress cannot leave it stale for the next
        // one.
        let stay_blanked = std::mem::take(&mut self.lock_next_stays_blanked);

        if self.locked && self.lock_screen_is_drawing() {
            tracing::info!("lock: a locker is already drawing; leaving it alone");
            return;
        }

        // A configured delay stands the lock black for the delay first, so
        // an accidental lock gives the person ten seconds of darkness to
        // remember the chord in rather than a lock screen they think the
        // machine wedged on. The first request arms it; a second request
        // inside the window finds one already running and leaves it alone —
        // the idle deadline firing while the lid waits out the same window
        // must not restart the clock every tick.
        if self.idle.lock_pending() {
            return;
        }
        if let Some(delay) = self.idle_settings.delay() {
            self.arm_lock_delay(delay, stay_blanked);
            return;
        }

        // Said out loud because "it locked without going black" is otherwise
        // indistinguishable from a delay that was never loaded: the setting
        // lives in `idle.lock_delay`, and a lock that skips the black phase
        // is one whose `idle_settings.lock_delay` is absent or zero.
        tracing::info!(
            "lock: no delay configured (idle.lock_delay={:?}); locking at once",
            self.idle_settings.lock_delay
        );
        self.perform_lock();
    }

    /// Lock for a suspend that is on its way down — logind's PrepareForSleep,
    /// answered on the sleep watch's ack (`crate::power::watch_sleep`).
    ///
    /// Immediate, never the idle delay: the delay is a black window that
    /// input cancels (`arm_lock_delay`), and a machine that sleeps inside it
    /// resumes with the cancel still armed — the first keypress back would
    /// wave the lock away. The session is going down now; the lock must be
    /// up before it does, not ten seconds after it wakes. A pending delay is
    /// cleared for the same reason: its tick must not re-lock over this one.
    ///
    /// The idle policy decides whether this locks at all (`Settings::locks`):
    /// the deck's `lock_after = 0` is a handheld with nothing to hide, and a
    /// suspend is no more reason to lock it than an idle minute is.
    pub fn lock_before_sleep(&mut self) {
        if !self.idle_settings.locks() {
            return;
        }
        // A lock already up is left alone; one whose locker stopped drawing
        // is re-locked, the same recovery `lock_session` allows — a sleep is
        // a bad time to discover the lock screen crashed an hour ago.
        if self.locked && self.lock_screen_is_drawing() {
            return;
        }
        self.idle.clear_lock();
        self.lock_next_stays_blanked = false;
        tracing::info!("lock: suspending; locking before sleep");
        self.perform_lock();
    }

    /// Lock the session now, delayed or not — the delay hop lives in
    /// [`ViewportState::lock_session`], and its countdown in
    /// [`ViewportState::lock_delay_tick`].
    fn perform_lock(&mut self) {
        // A lock is a session state change, and the idle tick now refreshes
        // the inhibitor answer conditionally; settle it here so a hold taken
        // or dropped around the lock is not carried into a policy that has
        // just been switched on by the reload which may have caused it.
        self.refresh_idle_inhibit();

        match self.lock_mode.clone() {
            crate::lock::Mode::Command(command) => {
                let display = self.child_display_env();
                crate::input::spawn_with_env(&command, &display)
            }
            // No locker configured, which used to be a warning and nothing
            // else: `lock` bound to a chord did nothing, and the lid and the
            // idle deadline did nothing either. Now it is the shell's own lock
            // screen. See `crate::lock` for why that is the better default and
            // what a desk with no keyboard could not do before it.
            crate::lock::Mode::BuiltIn => self.lock_with_shell(),
        }
    }

    /// Stand a lock up black for the delay, and lock when it runs out.
    ///
    /// The outputs go off, not merely dark: a black frame still lights the
    /// panel. The countdown is orphaned rather than disarmed — activity
    /// during the black phase clears the idle pending flag (and brings the
    /// outputs back through the wake path), and the tick that later fires
    /// finds nothing pending and does nothing.
    fn arm_lock_delay(&mut self, delay: std::time::Duration, keep_blanked: bool) {
        tracing::info!("lock: standing black for {delay:?} before locking");
        // Armed before the pending flag is set, and the result is the rest of
        // this function. The countdown is the only thing that ever takes the
        // lock out of the black window: with `idle.lock_pending()` set and no
        // timer behind it the session stays unlocked for ever, and every
        // later `lock_session` returns on the pending flag — the idle
        // deadline, the lid and the `lock` binding all do nothing, silently,
        // on the one state where doing nothing is a security hole. A delay
        // that cannot be armed fails closed: lock now.
        if !self.lock_delay_timer.arm(&self.loop_handle, delay) {
            tracing::warn!(
                "lock: the {delay:?} delay could not be armed; locking now rather than \
                 leaving the session unlocked"
            );
            if keep_blanked {
                self.blank_screens();
            }
            self.perform_lock();
            return;
        }
        self.lock_delay_keep_blanked = keep_blanked;
        self.idle.arm_lock();
        self.blank_screens();
    }

    /// The black window ran out: lock for real. A cancelled delay is
    /// orphaned rather than disarmed, so this finds nothing pending and
    /// stays out of the way.
    pub(super) fn lock_delay_tick(&mut self) {
        if !self.idle.lock_pending() {
            return;
        }
        self.idle.clear_lock();
        let keep_blanked = std::mem::take(&mut self.lock_delay_keep_blanked);
        tracing::info!("lock: delay over; locking");
        if keep_blanked {
            // A lock that asked for the dark — the idle deadline, the
            // `lock+blank` binding — leaves the outputs off: the desk went
            // dark and should not flash bright with the locker. The shell
            // draws the lock screen into its buffer regardless, and the
            // renderer fails closed to black until it has, so the input that
            // wakes the outputs never reveals the desktop — only the lock
            // screen.
            tracing::info!("lock: keeping the outputs blanked until input");
        } else {
            // A lock that asked for the screen shows the lock screen at once —
            // the outputs must be back on for it to draw on.
            self.set_outputs_enabled(true);
        }
        self.perform_lock();
    }

    /// Let go of every input grab before a lock screen takes the seat.
    ///
    /// An open popup holds a keyboard grab that keeps forwarding keys to its
    /// menu and makes Smithay ignore a later `set_focus`; a lock that only
    /// moved focus would leave the password going into whatever menu was
    /// open. Pointer grabs are dropped for the same reason — a drag holding
    /// the pointer would keep clicks away from the lock screen. Touch grabs
    /// too: a touch drag-and-drop grab forwards the whole touch stream, so
    /// leaving it standing would hand the lock screen's fingers to the
    /// dragging client. The caller
    /// sets focus again afterwards, so the focus a grab restores on the way
    /// out is immediately replaced.
    ///
    /// A compositor drag — `Mod4` held with a button down, moving or resizing a
    /// window — is not a seat grab, so the pointer `unset_grab` above does not
    /// end it: the state is this one's own. Left running it keeps swallowing
    /// the lock screen's clicks and emitting `layout.drag` deltas for a desk
    /// nobody can see. Ended here because this is the one place both lock paths
    /// pass through — the shell's own screen and an `ext-session-lock-v1`
    /// client — and a drag that outlived either would be exactly the same
    /// defect. The end is announced to the shell through the same
    /// `layout.drag.end` a button release sends.
    pub(crate) fn release_input_grabs(&mut self) {
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.unset_grab(self);
        }
        if let Some(pointer) = self.seat.get_pointer() {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            let time = smithay::backend::input::InputTime::now();
            pointer.unset_grab(self, serial, time);
        }
        if let Some(touch) = self.seat.get_touch() {
            touch.unset_grab(self);
        }
        self.finish_pointer_drag();
    }

    /// Lock the session and ask the shell to draw the lock screen.
    ///
    /// The compositor takes the lock itself here rather than waiting for a
    /// client to ask for one, which is the whole difference between this and
    /// the ext-session-lock path: there is no second process to crash, so
    /// there is nothing to wait for. Everything the protocol handler does on a
    /// `lock` request is done here for the same reasons, and the comments
    /// there are the argument for each of them.
    ///
    /// What the page then has to do is in `Event::SessionLock`. What happens
    /// if it does not is the point of `lock_screen_is_drawing`: the session is
    /// locked from this line onwards whatever the shell does next, and nothing
    /// of the shell's buffer reaches the screen until it has said it has drawn
    /// *and* painted a frame after saying so.
    fn lock_with_shell(&mut self) {
        // A new lock is a new generation, always — including a re-lock of a
        // session that is already locked with a shell that has stopped
        // drawing. The old generation's `drawn` must not carry over, because
        // the page that sent it is the page that stopped.
        self.lock_generation = self.lock_generation.wrapping_add(1);
        self.lock_shell_drawn = None;
        self.lock_attempt = None;
        // This lock is the shell's, whatever held the session before it. An
        // external locker that had been holding a session the shell is now
        // taking over is not drawn and not typed into any more, and its
        // messages name the generation just replaced above.
        self.lock_owned_by_shell = true;
        self.finish_accepted_lock();
        self.cancel_gesture();
        self.locked = true;
        self.release_held_keys();
        self.pending_click.clear();
        self.shell_grabbed_buttons.clear();
        self.input_bookkeeping.clear_suppressed_buttons();
        self.suspend_input_capture();
        // A popup's grab and an open portal chooser both outlive a focus
        // move. Dropping the grabs first lets the lock screen take the seat,
        // and cancelling the chooser answers its application and puts the
        // keyboard nowhere (`restore_focus` refuses while locked). The same
        // call ends a compositor drag the hand still has — see
        // `release_input_grabs`.
        self.release_input_grabs();
        self.cancel_screencast_pick();
        // As in the protocol handler's `lock`: a captured pointer is not
        // re-aimed by `refresh_pointer_focus`, so end any capture first,
        // then recompute — while locked that answers with nothing, which
        // sends the window under the pointer its leave.
        self.release_any_capture();
        let _ = self.refresh_pointer_focus();
        self.locked_at = Some(std::time::Instant::now());
        self.lock_warned = false;
        self.lock_surfaces.clear();

        let generation = self.lock_generation;
        let can_authenticate = self.authenticator.online();
        if !can_authenticate {
            // Loud, because from the front this is a password box that will
            // never open and there is nothing on screen that could explain
            // why. Locked anyway: a session that refuses to lock because it
            // cannot check a password is a laptop that goes into a bag with
            // the desktop on screen.
            tracing::error!(
                "lock: no authentication worker, so no password can be checked. \
                 The session is locked all the same — the way out is another VT \
                 (Ctrl+Alt+F1..F12) or an idle.lock_command that runs a locker \
                 of its own."
            );
        }
        tracing::info!("session locked; the shell draws the lock screen (lock {generation})");
        self.notify(&viewport_ipc::Event::SessionLock {
            generation,
            can_authenticate,
        });

        // The keyboard goes to the shell, which is the opposite of what the
        // protocol handler does and is right for the same reason. There, focus
        // is dropped because the locker has not made its surface yet and the
        // window that had the keyboard must not keep it; here the surface that
        // will draw the lock screen already exists, and the password has to go
        // somewhere. Nothing else can reach it: `surface_under` answers with
        // the shell and nothing else while the session is locked, and no
        // binding fires.
        self.focus_lock_shell();
        self.needs_render = true;
    }

    /// Put the keyboard on the shell for a lock it is drawing.
    ///
    /// Called at the lock and again whenever the shell restarts under one, so
    /// a page that crashed and came back is typable without the person having
    /// to find the mouse — which on the desk this feature exists for is not a
    /// thing they have.
    pub fn focus_lock_shell(&mut self) {
        // Ownership, not the configured mode: an external locker on a machine
        // configured for the built-in screen is still the thing the keyboard
        // has to go to.
        if !shell_owns_lock(self.locked, self.lock_owned_by_shell) {
            return;
        }
        if !self.focus_shell_at(None) {
            // No shell client to focus. Either the WPE backend, which is not a
            // client and takes keys another way, or a compositor running with
            // no shell at all — a test. Focus goes nowhere rather than staying
            // on the window that had it.
            if let Some(keyboard) = self.seat.get_keyboard() {
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                keyboard.set_focus(self, None, serial);
            }
        }
    }

    /// The shell says it has painted the lock screen.
    ///
    /// Recorded with the desktop page's own committed-frame count at the
    /// moment it was said, which is the half of the rule that a message cannot
    /// fake: see `lock_screen_is_drawing`.
    pub fn lock_screen_drawn(&mut self, generation: u64) {
        if !shell_owns_lock(self.locked, self.lock_owned_by_shell) {
            return;
        }
        if generation != self.lock_generation {
            tracing::debug!(
                "lock: the shell says it drew lock {generation}, but this is lock {}",
                self.lock_generation
            );
            return;
        }
        if self.lock_shell_drawn.map(|(lock, _)| lock) == Some(generation) {
            return;
        }
        tracing::info!("lock: the shell has drawn lock {generation}");
        // The desktop page's own count, not every page's: another monitor's
        // page painting must not stand in for a frame the desktop has not
        // painted.
        self.lock_shell_drawn = Some((generation, self.shell_desktop_frames));
        self.needs_render = true;
    }

    /// Somebody typed a password at the lock screen.
    ///
    /// Handed to the worker thread and answered later; nothing here waits.
    /// Every refusal below answers the page rather than dropping the message,
    /// because a lock screen whose Enter key does nothing is indistinguishable
    /// from one that is broken, and the person's next move is to hold the
    /// power button.
    pub fn try_unlock(&mut self, generation: u64, password: viewport_ipc::request::Secret) {
        if !shell_owns_lock(self.locked, self.lock_owned_by_shell) {
            // Nothing to unlock, or a locker of somebody else's is holding it
            // — in which case this compositor has no business checking a
            // password on its behalf, and unlocking on one would be a way
            // past a lock screen it does not own. The configured mode cannot
            // answer this: an external locker can hold a session configured
            // for the built-in screen.
            return;
        }
        if generation != self.lock_generation {
            tracing::debug!("lock: a password arrived for lock {generation}, which is over");
            return;
        }
        if self.lock_attempt.is_some() {
            tracing::debug!("lock: an attempt is already with PAM; dropping this one");
            return;
        }
        if !self.authenticator.ask(crate::lock::Attempt {
            generation,
            password,
        }) {
            self.notify(&viewport_ipc::Event::SessionLockError {
                generation,
                message: "this session cannot check a password".to_owned(),
            });
            return;
        }
        self.lock_attempt = Some(generation);
    }

    /// What PAM said about it.
    pub fn handle_lock_verdict(&mut self, verdict: crate::lock::Verdict) {
        if self.lock_attempt == Some(verdict.generation) {
            self.lock_attempt = None;
        }
        if !shell_lock_message_applies(
            self.locked,
            self.lock_owned_by_shell,
            verdict.generation,
            self.lock_generation,
        ) {
            // The lock ended while the stack was thinking — a takeover, a
            // `viewport msg`. The verdict is about a lock that is over, and a
            // true one must not unlock the lock that came after it. The
            // ownership half is the same fact for a verdict: PAM checks
            // passwords for this compositor's own screen, not for an external
            // locker that took the session while the stack was busy.
            return;
        }
        if verdict.ok {
            tracing::info!("lock: the password was accepted");
            self.unlock_session();
            return;
        }
        let message = verdict
            .message
            .unwrap_or_else(|| "that password was not accepted".to_owned());
        // At info, not warn, and without a user name: a wrong password at a
        // lock screen is the ordinary case — somebody typing with the caps
        // lock on — and a log that shouts about it teaches people to ignore
        // the log.
        tracing::info!("lock: refused — {message}");
        self.notify(&viewport_ipc::Event::SessionLockError {
            generation: verdict.generation,
            message,
        });
    }

    /// The page that draws the built-in lock screen is not there any more.
    ///
    /// Called from every place the page on screen stops being the page that
    /// drew it: its process exited, its toplevel went away, its control
    /// connection dropped. One entry point, so the three cannot answer
    /// differently — and the answer is always the same three things.
    ///
    /// The session stays locked, and stays the shell's: `locked` and
    /// `lock_owned_by_shell` are read and never written here. A page that
    /// crashes, hangs or loses its socket is not a password, and the only way
    /// out of a lock is a verdict from PAM through [`Self::unlock_session`] —
    /// a shell that could unlock by dying would be a lock screen anything with
    /// a signal could dismiss.
    ///
    /// What it drew is withdrawn, so the renderer's `shell_lock` gate
    /// (`render_frame.rs`) falls to black rather than composing whatever that
    /// page paints next. Both facts are needed for the fall-through this
    /// guards: with the lock kept and the drawn record dropped, the frame is
    /// black; with only the lock kept, the last thing the page said was that
    /// it had drawn a lock screen, and its next frames — a desktop, after a
    /// crash its page reloaded from — would be put on screen as one.
    ///
    /// And said once, naming the cause: a black screen with nothing in the log
    /// is indistinguishable from a slow page, and the person's next move is to
    /// hold the power button. `lock_shell_drawn` is the once — it is taken
    /// here, so a second loss of the same lock has nothing to withdraw and
    /// nothing new to report, and a fresh lock restarts the story.
    pub(crate) fn lock_shell_gone(&mut self, why: &str) {
        if !shell_owns_lock(self.locked, self.lock_owned_by_shell) {
            // Not this compositor's lock screen: an external locker draws its
            // own surfaces and an unlocked session has none to lose.
            return;
        }
        if self.lock_shell_drawn.is_some() {
            tracing::error!(
                "lock: {why} while the session was locked. The session stays locked \
                 and the screen goes black until a page draws a lock screen of its \
                 own and says so; if none does, the way out is another VT \
                 (Ctrl+Alt+F1..F12)."
            );
        }
        self.forget_lock_screen();
        self.needs_render = true;
    }

    /// Take the built-in lock screen down.
    ///
    /// Only ever called with a verdict behind it. There is no other caller and
    /// deliberately no IPC message that reaches it: an `unlock` on the control
    /// socket would be a lock screen anything on the machine could dismiss.
    fn unlock_session(&mut self) {
        self.locked = false;
        self.lock_owned_by_shell = false;
        self.accepted_lock = None;
        self.locked_at = None;
        self.lock_warned = false;
        self.lock_shell_drawn = None;
        self.lock_attempt = None;
        self.lock_surfaces.clear();
        tracing::info!("session unlocked");
        self.notify(&viewport_ipc::Event::SessionUnlock);
        // As in the protocol handler's `unlock`: settle the inhibitor answer
        // for the state change, and put the pointer back on whatever is
        // under it now that the desk is visible again.
        self.refresh_idle_inhibit();
        let _ = self.refresh_pointer_focus();
        // Back to whatever the desktop decides, which for an empty desk is the
        // shell and for a desk with windows is the window that had the
        // keyboard before the lock. `focus_shell_if_idle` is the floor under
        // both; a window that wants the keyboard back takes it on the next
        // click, exactly as it would after any other loss of focus.
        self.focus_shell_if_idle();
        self.needs_render = true;
    }

    /// Turn the screens off now.
    ///
    /// Flagged as though the deadline had done it, so the next input brings
    /// them back through the same path. Blanking without that leaves no way to
    /// undo it short of a deadline that has already fired.
    pub fn blank_screens(&mut self) {
        self.idle.force_blank();
        self.set_outputs_enabled(false);
    }
}

/// Whether this compositor's own shell lock screen may drive the lock.
///
/// The one answer every built-in-lock message gate asks, in a free function so
/// it can be unit-tested without a whole `ViewportState`. The configured
/// `lock_mode` is deliberately not part of it: a session configured for the
/// built-in screen can still be locked by an `ext-session-lock-v1` client, and
/// this compositor has no business checking its passwords, moving its keyboard,
/// or drawing its own page over it.
fn shell_owns_lock(locked: bool, lock_owned_by_shell: bool) -> bool {
    locked && lock_owned_by_shell
}

/// Whether a message naming `generation` belongs to the lock now in force.
///
/// Both halves matter for the same reason: the session has to be locked, this
/// compositor has to own it, and the message has to name the current lock.
fn shell_lock_message_applies(
    locked: bool,
    lock_owned_by_shell: bool,
    generation: u64,
    current_generation: u64,
) -> bool {
    shell_owns_lock(locked, lock_owned_by_shell) && generation == current_generation
}

/// Whether the desktop page has painted since it said it drew the lock screen.
///
/// The count compared here is `shell_desktop_frames`, which only the page
/// running the desktop increments; a `--url` page painting does not move it.
pub(crate) fn lock_frame_has_landed(recorded: u64, current: u64) -> bool {
    current > recorded
}

#[cfg(test)]
mod lock_power_tests {
    use super::*;

    /// The configuration is still `Mode::BuiltIn` here; ownership is what says
    /// the shell is not the lock screen. This is the bug an external locker on
    /// the default config used to hit.
    #[test]
    fn an_external_locker_owns_a_lock_the_shell_must_not_touch() {
        assert!(!shell_owns_lock(true, false));
        assert!(!shell_lock_message_applies(true, false, 7, 7));
    }

    /// The built-in flow has to keep working: the shell owns the lock it took,
    /// under the generation it took it at.
    #[test]
    fn the_shell_owns_its_own_lock() {
        assert!(shell_owns_lock(true, true));
        assert!(shell_lock_message_applies(true, true, 7, 7));
    }

    #[test]
    fn an_unlocked_session_owns_nothing() {
        assert!(!shell_owns_lock(false, true));
        assert!(!shell_lock_message_applies(false, true, 7, 7));
    }

    /// Releasing the grabs at lock covers the touch seat too.
    ///
    /// A touch drag-and-drop grab forwards downs, motion and the drop to
    /// its source client. The lock paths unset the keyboard and pointer
    /// grabs and left that one standing, so a finger down at the lock
    /// screen went to whichever client had been dragging when it fell.
    #[test]
    fn releasing_the_grabs_at_lock_covers_touch() {
        let power = include_str!("lock_power.rs");
        let power = power.split("#[cfg(test)]").next().unwrap_or(power);
        let start = power
            .find("pub(crate) fn release_input_grabs(")
            .expect("release_input_grabs");
        let body = &power[start..start + 900];
        assert!(
            body.contains("touch.unset_grab(self)"),
            "the touch grab is released with the keyboard and pointer ones"
        );
    }

    #[test]
    fn a_message_for_an_older_lock_is_over() {
        assert!(!shell_lock_message_applies(true, true, 6, 7));
        assert!(!shell_lock_message_applies(true, false, 6, 6));
    }

    #[test]
    fn the_lock_screen_needs_a_desktop_frame_after_the_message() {
        assert!(!lock_frame_has_landed(10, 10), "the message is not a frame");
        assert!(lock_frame_has_landed(10, 11), "the next frame is");
        assert!(lock_frame_has_landed(0, 1));
    }

    /// A lost shell screen never releases the lock.
    ///
    /// `lock_shell_gone` is the whole of what a shell that crashes, hangs,
    /// drops its socket or loses its toplevel does to a lock, and the one
    /// thing it must not do is let go: killing the shell is the obvious way
    /// past a lock screen this compositor draws itself, so the only writer of
    /// `locked = false` is `unlock_session`, and the only caller of that is a
    /// verdict PAM said was right.
    ///
    /// A `ViewportState` cannot be built in a unit test — this file's
    /// `every_builtin_lock_gate_asks_ownership_not_the_configured_mode` has
    /// the same problem and answers it the same way — so the invariant is
    /// checked against the sources it is written in.
    #[test]
    fn only_a_verified_password_releases_a_lock() {
        let power = include_str!("lock_power.rs");
        let power = power.split("#[cfg(test)]").next().unwrap_or(power);

        // One assignment, in one function.
        assert_eq!(
            power.matches("self.locked = false;").count(),
            1,
            "the lock must have exactly one way out"
        );
        let unlock = power.find("fn unlock_session(").expect("unlock_session");
        let unlock_body = &power[unlock..];
        let unlock_body = &unlock_body[..unlock_body
            .find("fn blank_screens(")
            .expect("the end of unlock_session")];
        assert!(
            unlock_body.contains("self.locked = false;"),
            "the only way out of a lock is `unlock_session`"
        );
        assert!(
            unlock_body.contains("self.lock_owned_by_shell = false;"),
            "and it takes the ownership with it"
        );

        // The loss path reads the lock and writes none of it.
        let gone = power.find("fn lock_shell_gone(").expect("lock_shell_gone");
        let gone_body = &power[gone..];
        let gone_body = &gone_body[..gone_body
            .find("fn unlock_session(")
            .expect("the end of lock_shell_gone")];
        assert!(
            gone_body.contains("shell_owns_lock(self.locked, self.lock_owned_by_shell)"),
            "the loss path must ask whose lock it is, not the configured mode"
        );
        assert!(
            !gone_body.contains("self.locked ="),
            "a shell that goes away is not a password"
        );
        assert!(
            !gone_body.contains("self.lock_owned_by_shell ="),
            "and it does not take the lock's ownership either"
        );
        assert!(
            gone_body.contains("self.forget_lock_screen();"),
            "what it drew has to be withdrawn, or a locked desk shows its next frame"
        );

        // `unlock_session` is reached from the verdict, behind its gates.
        assert_eq!(
            power.matches("self.unlock_session();").count(),
            1,
            "nothing but the verdict may unlock"
        );
        let verdict = power
            .find("fn handle_lock_verdict(")
            .expect("handle_lock_verdict");
        let verdict_body = &power[verdict..];
        let verdict_body = &verdict_body[..verdict_body
            .find("fn lock_shell_gone(")
            .expect("the end of handle_lock_verdict")];
        assert!(
            verdict_body.contains("if !shell_lock_message_applies("),
            "a verdict for an older, or somebody else's, lock is dropped"
        );
        assert!(
            verdict_body.contains("if verdict.ok {")
                && verdict_body.contains("self.unlock_session();"),
            "the accepted verdict is what unlocks"
        );

        // And the shell's own `session.unlock` cannot get there: nothing in
        // the request path calls it, and every built-in message gate asks
        // ownership first (see the test above).
        let apply = include_str!("../apply.rs");
        let apply = apply.split("#[cfg(test)]").next().unwrap_or(apply);
        assert!(
            !apply.contains("unlock_session("),
            "no IPC request reaches the unlock path directly"
        );
    }

    /// Every built-in-lock-screen gate asks ownership, not the configured
    /// mode.
    ///
    /// `shell_owns_lock` is the rule (`lock_power.rs`'s own doc comment names
    /// the bug it fixes), and four gates outside this file were written
    /// before it or missed by it: the locked-session hit test, the `shell_lock`
    /// frame gate, the `session.query` re-ask and the `unlock` notification.
    /// Each asked `lock_mode.is_built_in()`, which is true on the default
    /// configuration whatever took the lock — so an `ext-session-lock-v1`
    /// locker got its clicks routed to the shell behind it, had the shell's
    /// desktop buffer composited over it as a "lock screen", and was told by
    /// `session.query` to draw a second lock screen of its own.
    ///
    /// A `ViewportState` cannot be built in a unit test, so — like the
    /// lock-surface walks in `state/frame_barriers.rs` — the invariant is
    /// checked against the sources the gates are written in.
    #[test]
    fn every_builtin_lock_gate_asks_ownership_not_the_configured_mode() {
        let capture = include_str!("capture.rs");
        let capture = capture.split("#[cfg(test)]").next().unwrap_or(capture);
        let start = capture
            .find("pub fn surface_under(")
            .expect("surface_under");
        let rest = &capture[start..];
        let body = &rest[..rest
            .find("fn layer_surface_under(")
            .expect("the end of the locked branch")];
        assert!(
            !body.contains("lock_mode.is_built_in()"),
            "the locked hit test must not ask the configured mode"
        );
        assert!(
            body.contains("self.lock_owned_by_shell && self.lock_screen_is_drawing()"),
            "the locked hit test must ask whether the shell owns the lock"
        );

        let frame = include_str!("render_frame.rs");
        let frame = frame.split("#[cfg(test)]").next().unwrap_or(frame);
        let start = frame
            .find("shell_lock: self.locked")
            .expect("the shell_lock frame gate");
        let end = start
            + frame[start..]
                .find("\n        }\n")
                .expect("the end of the frame record");
        let body = &frame[start..end];
        assert!(
            !body.contains("lock_mode.is_built_in()"),
            "the shell_lock gate must not ask the configured mode"
        );
        assert!(
            body.contains("self.lock_owned_by_shell"),
            "the shell_lock gate must ask whether the shell owns the lock"
        );

        let apply = include_str!("../apply.rs");
        let apply = apply.split("#[cfg(test)]").next().unwrap_or(apply);
        let start = apply
            .find("Request::SessionQuery => {")
            .expect("SessionQuery");
        let end = start
            + apply[start..]
                .find("Request::SessionLock =>")
                .expect("the end of SessionQuery");
        let body = &apply[start..end];
        assert!(
            !body.contains("lock_mode.is_built_in()"),
            "session.query must not re-arm a lock screen under an external locker"
        );
        assert!(
            body.contains("state.lock_owned_by_shell"),
            "session.query must ask whether the shell owns the lock"
        );

        let lock = include_str!("../handlers/session_lock.rs");
        let lock = lock.split("#[cfg(test)]").next().unwrap_or(lock);
        let start = lock.find("fn unlock(&mut self) {").expect("unlock");
        let body = &lock[start..lock.find("fn new_surface(").expect("the end of unlock")];
        assert!(
            !body.contains("lock_mode.is_built_in()"),
            "unlock must not consult the configured mode"
        );
        assert!(
            body.contains("self.lock_owned_by_shell"),
            "unlock must ask whether the shell owns the lock"
        );
    }

    /// The power snapshot is told to the shell whenever the worker runs,
    /// widget or no widget.
    ///
    /// The low-battery warnings live in the shell (`checkLowBattery` in
    /// bar.js, driven from `power.update`), so gating the snapshot on a
    /// battery widget left the lid-policy-only laptop — worker alive for
    /// the lid, no widget drawn — with no warnings at all. A `ViewportState`
    /// cannot be built in a unit test, so — like the gates above — the
    /// invariant is checked against the sources: `handle_power` must not
    /// ask the widget, and `apply_lid` keeps the worker alive on the lid
    /// policy alone, which is the combination that used to strand it.
    #[test]
    fn power_snapshots_are_not_gated_on_a_battery_widget() {
        let power = include_str!("lock_power.rs");
        let power = power.split("#[cfg(test)]").next().unwrap_or(power);
        let start = power.find("pub fn handle_power(").expect("handle_power");
        let rest = &power[start..];
        let body = &rest[..rest
            .find("pub fn apply_lid_close(")
            .expect("the end of handle_power")];
        assert!(
            !body.contains("power.widget()"),
            "handle_power must not gate power.update on a battery widget"
        );
        assert!(
            body.contains("Event::PowerUpdate(snapshot)"),
            "handle_power must tell the shell the snapshot"
        );

        let apply = include_str!("config_apply.rs");
        let apply = apply.split("#[cfg(test)]").next().unwrap_or(apply);
        let start = apply.find("pub fn apply_lid(").expect("apply_lid");
        let rest = &apply[start..];
        let body = &rest[..rest
            .find("pub fn convert_workspace_rules(")
            .expect("the end of apply_lid")];
        assert!(
            body.contains("action != crate::power::LidAction::Ignore"),
            "a lid policy alone must keep the power worker alive, \
             which is what makes the ungated snapshot reachable"
        );
    }
}
