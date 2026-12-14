// SPDX-License-Identifier: GPL-3.0-or-later
//
// Idle: locking and blanking after a while. Ports src/idle.c.
//
// Two independent deadlines measured from the last input, and neither is the
// other's business — a screen that blanks is not locked, and a session that is
// locked need not be dark. Both are off unless the config file asks for them,
// because a compositor that blanks a screen nobody asked it to blank is worse
// than one that never does.

use std::time::{Duration, Instant};

/// Which half of an input event this is, as far as a blank is concerned.
///
/// The only distinction that matters here: a release cannot have been meant to
/// wake anything, because the hand that pressed the chord has to come off it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// A press, a motion, a scroll — anything somebody did on purpose.
    Deliberate,
    /// A key or button coming back up.
    Release,
}

/// What the config asks for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    /// Seconds of inactivity before the session locks. Zero or absent is off.
    pub lock_after: Option<i64>,
    /// Seconds before the outputs are turned off. Zero or absent is off.
    pub blank_after: Option<i64>,
    /// Seconds the outputs stay black after a lock is asked for, before it
    /// actually locks. Zero or absent is off, and locking then is immediate
    /// as it has always been. A positive value is a deliberate head start for
    /// the lock screen: security is on a clock, and a long gap is a long
    /// unlocked black screen, so only a person who asked for it gets it.
    pub lock_delay: Option<i64>,
    pub lock_command: Option<String>,
    /// Seconds of inactivity before the panel starts to dim. Zero or absent is
    /// off. The dim ramps the brightness down from full toward `dim_floor`
    /// across the window from here to `blank_after`, so the idle window is
    /// spent at falling drive rather than full-brightness-then-off — an OLED
    /// panel ages by exposure, and a desk left bright for the whole idle
    /// window is exposure nobody asked for.
    pub dim_after: Option<i64>,
    /// The brightness the dim ramps down to, 0..1 (a multiplier on the gamma
    /// ramp). Absent is 0 — fully dark by the end of the window, just before
    /// the blank. Clamped to [0, 1]; a floor of 1 is no dim at all.
    pub dim_floor: Option<f64>,
}

impl Settings {
    /// Whether anything here needs a timer at all.
    pub fn wanted(&self) -> bool {
        self.lock_after.unwrap_or(0) > 0
            || self.blank_after.unwrap_or(0) > 0
            || self.dim_after.unwrap_or(0) > 0
    }

    /// Whether this session locks at all — the idle deadline's policy, and
    /// the sleep watch's with it: a suspend is no more reason to lock a deck
    /// that asked for no lock than an idle minute is. Blanking alone is not
    /// locking; a screen that goes dark is not a session that is shut.
    pub fn locks(&self) -> bool {
        self.lock_after.unwrap_or(0) > 0
    }

    /// The brightness multiplier the panel should wear at this idle elapsed
    /// time: 1.0 until `dim_after`, then a linear ramp down to `dim_floor` by
    /// `blank_after` (or, with no blank set, over the minute following
    /// `dim_after`), holding at the floor afterwards. Any input resets the
    /// idle clock, which returns this to 1.0.
    pub fn dim_level(&self, elapsed: Duration) -> f64 {
        let Some(after) = self.dim_after.filter(|a| *a > 0) else {
            return 1.0;
        };
        let floor = self.dim_floor.unwrap_or(0.0).clamp(0.0, 1.0);
        let secs = elapsed.as_secs_f64();
        let start = after as f64;
        if secs <= start {
            return 1.0;
        }
        let end = self
            .blank_after
            .filter(|b| *b > after)
            .map(|b| b as f64)
            .unwrap_or(start + 60.0);
        if secs >= end {
            return floor;
        }
        let t = (secs - start) / (end - start);
        1.0 + (floor - 1.0) * t
    }

    /// How long a lock request stands black before it locks, or nothing.
    ///
    /// Negative reads as off: a delay cannot be negative, and a nonsense
    /// negative coming from a config typo is more useful silently ignored
    /// than a panic on a duration conversion.
    pub fn delay(&self) -> Option<Duration> {
        let seconds = self.lock_delay.filter(|s| *s > 0)?;
        Some(Duration::from_secs(seconds as u64))
    }
}

/// What the timer decided to do this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Actions {
    pub lock: bool,
    pub blank: bool,
}

/// How long since the last input, and what has already fired.
#[derive(Debug)]
pub struct Idle {
    /// The anchor every deadline is measured from.
    ///
    /// Not public: `idle_tick` reads the quiet time through [`Self::elapsed`],
    /// so the one conversion from an anchor to an elapsed stretch lives next
    /// to the deadlines that read it rather than in the event loop.
    since: Instant,
    locked: bool,
    blanked: bool,
    /// Whether the chord that asked for this blank is still on its way up.
    ///
    /// Blanking is reachable from a key chord, and a chord is at least two
    /// events: the press that asks for it and the release that follows. Without
    /// this the release is activity, activity wakes the screens, and the
    /// binding appears to do nothing at all (`src/idle.c:53`).
    ///
    /// The C build waited out a stretch of wall time instead, which is the
    /// wrong quantity: for as long as it ran, keys typed at a dark screen went
    /// into whatever held focus with nothing to show for them. Releases are
    /// what has to be ignored, so releases are what is ignored — a press, a
    /// click or a moved mouse brings the screens back on the spot.
    awaiting_release: bool,
    /// A lock was asked for and is standing black for its delay.
    ///
    /// The lock has not happened: the session is still unlocked, and the only
    /// thing standing between the person and the desktop is a black output.
    /// `activity` cancels it, because a deliberate act in the black phase
    /// means somebody is there — the very accident the delay exists to
    /// forgive. A release the chord left in flight does not, for the blank's
    /// own reason above.
    pending_lock: bool,
    /// Something is holding idle off — a video player, usually.
    inhibited: bool,
}

impl Default for Idle {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            locked: false,
            blanked: false,
            awaiting_release: false,
            pending_lock: false,
            inhibited: false,
        }
    }
}

impl Idle {
    /// The policy changed under a desk that may have been quiet for an hour,
    /// so both deadlines start again from now.
    ///
    /// Not `activity`: nothing arrived, so nothing is woken. A desk that is
    /// blanked stays blanked, and a session that is locked stays locked —
    /// this only stops a deadline turned on (or shortened) at runtime from
    /// firing on the next tick off a `since` nobody chose.
    pub fn rearm(&mut self) {
        self.since = Instant::now();
    }

    /// How long the desk has been quiet — what a tick is measured against.
    ///
    /// The idle tick feeds this straight to [`Self::tick`], so a re-arm and a
    /// deadline are read off the same anchor and cannot disagree. The tests
    /// move that anchor instead of sleeping, which is the only way to stand
    /// in for an hour of quiet.
    pub fn elapsed(&self) -> Duration {
        self.since.elapsed()
    }

    /// Input arrived, so both deadlines start again.
    ///
    /// Returns whether the screens were blanked and need bringing back, which
    /// is the one thing activity has to undo rather than merely reset.
    pub fn activity(&mut self, activity: Activity) -> bool {
        // Still the keystroke that asked for this coming back up. Nothing is
        // reset either, not only the wake suppressed: treating the chord as
        // activity would also re-arm the deadlines it just pre-empted.
        if self.blanked && self.awaiting_release && activity == Activity::Release {
            return false;
        }

        self.since = Instant::now();
        self.locked = false;
        let was_blanked = self.blanked;
        let cancelled = self.pending_lock;
        self.pending_lock = false;
        self.blanked = false;
        self.awaiting_release = false;
        // A cancelled lock delay is a wake in the same sense a blank is:
        // the outputs are dark and something has to bring them back out of
        // the cancel, or the desktop stays black under a live session.
        was_blanked || cancelled
    }

    /// Stand a lock up for its delay: blank now, lock when the delay runs out.
    ///
    /// The pending flag is what the ending tick and `activity` settle
    /// between them: a deliberate act while the screens are dark cancels
    /// instead of locking, while a late tick after a cancel finds nothing
    /// pending and does nothing.
    pub fn arm_lock(&mut self) {
        self.pending_lock = true;
    }

    /// What a bus peer's "somebody is there" does to the idle state.
    ///
    /// `org.freedesktop.ScreenSaver.SimulateUserActivity` reaches
    /// [`Self::activity`] with [`Activity::Deliberate`] today, and
    /// `activity`'s contract is the whole of it: it clears
    /// `pending_lock`. So any background process on the session bus —
    /// anything that can open a D-Bus connection — could abort a lock delay
    /// the user started by hand or that the idle deadline armed, by calling
    /// the one method whose entire purpose is "pretend there was input".
    /// A lock countdown is not an idle deadline: it is a thing the user
    /// asked to happen, and the person walking away is the one who must be
    /// there to cancel it.
    ///
    /// This is the deliberate-act half alone: the idle clock restarts and a
    /// deadline-blanked screen wakes, because "somebody is there" means the
    /// same thing as somebody being there — but a lock delay that is already
    /// counting stays counting, and the tick that ends it still locks.
    pub fn simulate_activity(&mut self) -> bool {
        let was_blanked = self.blanked;
        self.since = Instant::now();
        self.locked = false;
        self.blanked = false;
        self.awaiting_release = false;
        was_blanked
    }

    /// Whether a lock is standing black inside its delay.
    pub fn lock_pending(&self) -> bool {
        self.pending_lock
    }

    /// Take a pending lock off the books, as when its delay ran out.
    pub fn clear_lock(&mut self) {
        self.pending_lock = false;
    }

    /// Take or drop a hold on idle, and restart the clock on either edge.
    ///
    /// The re-arm is the whole reason this is not a setter. Taking the hold
    /// cancels a deadline that was about to pass, and letting it go starts
    /// the countdown again from the release rather than from whenever the
    /// hold went up — a film that ran for two hours must not lock the session
    /// the second it stops.
    ///
    /// Both edges, and not only `tick` while the hold stands, because a hold
    /// taken and released between two ticks would otherwise never be seen:
    /// the flags match again by the time the next tick looks, and it fires off
    /// the `since` nobody chose.
    ///
    /// Only a change re-arms. `refresh_idle_inhibit` reports the same answer
    /// once a tick, and a clock restarted on every one of those would keep
    /// the deadlines from ever running.
    pub fn set_inhibited(&mut self, inhibited: bool) {
        if self.inhibited == inhibited {
            return;
        }
        self.inhibited = inhibited;
        self.since = Instant::now();
    }

    /// Whether the last refresh found something holding idle off.
    ///
    /// Read by `idle_tick` so a refresh can be skipped while the policy is off
    /// without leaving a released hold latched.
    pub fn inhibited(&self) -> bool {
        self.inhibited
    }

    /// Whether the screens are currently blanked.
    ///
    /// Read by `frame_for`, which builds a black frame for a blanked desk —
    /// the lock delay's black phase included — and by the tests, which is
    /// what checks that a deadline actually blanked them rather than only
    /// setting a flag.
    pub fn blanked(&self) -> bool {
        self.blanked
    }

    /// Mark the screens as blanked without a deadline having passed.
    ///
    /// Flagged as though the timer had done it, so the next keypress brings
    /// them back through the same path. Blanking without that leaves no way to
    /// undo it short of a deadline that has already fired
    /// (`src/idle.c:154`).
    pub fn force_blank(&mut self) {
        self.blanked = true;
        self.awaiting_release = true;
    }

    /// What to do, given how long it has been.
    ///
    /// Each fires once per idle period; `activity` is what re-arms them.
    pub fn tick(&mut self, settings: &Settings, elapsed: Duration) -> Actions {
        if self.inhibited {
            // Nothing fires under a hold, and nothing is re-anchored here
            // either: that belongs to the hold's own edges (`set_inhibited`),
            // which is the only place that sees a hold taken and dropped
            // between two ticks. Re-anchoring on every tick would instead
            // count from whichever tick the hold happened to stand through.
            return Actions::default();
        }

        let seconds = elapsed.as_secs() as i64;
        let mut actions = Actions::default();

        if let Some(after) = settings.lock_after.filter(|a| *a > 0) {
            if !self.locked && seconds >= after {
                self.locked = true;
                actions.lock = true;
            }
        }
        if let Some(after) = settings.blank_after.filter(|a| *a > 0) {
            if !self.blanked && seconds >= after {
                self.blanked = true;
                // Deliberately not awaiting a release, though `src/idle.c:147`
                // starts its grace here. That grace exists to swallow the
                // release of the chord that asked for a blank, and a deadline
                // fires after a stretch of no input at all — there is no
                // release in flight to swallow. All it would buy here is a
                // screen that stays black through the keyboard being tidied up
                // under somebody's elbow.
                actions.blank = true;
            }
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(lock: Option<i64>, blank: Option<i64>) -> Settings {
        Settings {
            lock_after: lock,
            blank_after: blank,
            lock_delay: None,
            lock_command: Some("swaylock".to_owned()),
            dim_after: None,
            dim_floor: None,
        }
    }

    fn dim_settings(after: i64, blank: Option<i64>, floor: Option<f64>) -> Settings {
        Settings {
            dim_after: Some(after),
            blank_after: blank,
            dim_floor: floor,
            ..Settings::default()
        }
    }

    /// Stand in for a stretch of quiet without sleeping.
    ///
    /// Every deadline is measured from the anchor, so moving the anchor back
    /// is exactly what the passing of that time does to it — and unlike a
    /// sleep it does not make the suite slow.
    fn quiet_for(idle: &mut Idle, secs: u64) {
        idle.since = Instant::now() - Duration::from_secs(secs);
    }

    #[test]
    fn the_dim_is_off_unless_asked_for() {
        let s = settings(Some(300), Some(600));
        assert_eq!(s.dim_level(Duration::from_secs(10_000)), 1.0);
        assert!(!Settings::default().wanted());
        // A dim deadline alone is enough to want the timer.
        assert!(dim_settings(60, None, None).wanted());
    }

    #[test]
    fn the_dim_ramps_from_full_to_the_floor_across_the_window() {
        let s = dim_settings(100, Some(200), Some(0.0));
        // Full brightness until the dim deadline.
        assert_eq!(s.dim_level(Duration::from_secs(0)), 1.0);
        assert_eq!(s.dim_level(Duration::from_secs(100)), 1.0);
        // Halfway through the window, halfway down.
        assert!((s.dim_level(Duration::from_secs(150)) - 0.5).abs() < 1e-9);
        // At the blank deadline, the floor.
        assert_eq!(s.dim_level(Duration::from_secs(200)), 0.0);
        assert_eq!(s.dim_level(Duration::from_secs(900)), 0.0);
    }

    #[test]
    fn the_dim_floor_is_honoured_and_clamped() {
        let s = dim_settings(100, Some(200), Some(0.2));
        assert!((s.dim_level(Duration::from_secs(150)) - 0.6).abs() < 1e-9);
        assert_eq!(s.dim_level(Duration::from_secs(200)), 0.2);
        // A nonsense floor clamps into [0, 1] rather than inverting the ramp.
        let high = dim_settings(100, Some(200), Some(5.0));
        assert_eq!(high.dim_level(Duration::from_secs(200)), 1.0);
        let low = dim_settings(100, Some(200), Some(-1.0));
        assert_eq!(low.dim_level(Duration::from_secs(200)), 0.0);
    }

    #[test]
    fn the_dim_without_a_blank_ramps_over_the_following_minute() {
        let s = dim_settings(100, None, Some(0.0));
        assert_eq!(s.dim_level(Duration::from_secs(100)), 1.0);
        assert!((s.dim_level(Duration::from_secs(130)) - 0.5).abs() < 1e-9);
        assert_eq!(s.dim_level(Duration::from_secs(160)), 0.0);
        // A blank at or before the dim deadline is no window at all.
        let early = dim_settings(100, Some(50), Some(0.0));
        assert_eq!(early.dim_level(Duration::from_secs(160)), 0.0);
    }

    #[test]
    fn nothing_happens_without_a_deadline() {
        // Off unless asked for. A compositor that blanks a screen nobody asked
        // it to blank is worse than one that never does.
        let mut idle = Idle::default();
        let none = Settings::default();
        assert!(!none.wanted());
        assert_eq!(
            idle.tick(&none, Duration::from_secs(10_000)),
            Actions::default()
        );
    }

    #[test]
    fn a_zero_deadline_is_off_rather_than_immediate() {
        let mut idle = Idle::default();
        let zero = settings(Some(0), Some(0));
        assert!(!zero.wanted());
        assert_eq!(
            idle.tick(&zero, Duration::from_secs(60)),
            Actions::default()
        );
    }

    #[test]
    fn each_deadline_fires_once_per_idle_period() {
        // Otherwise the lock command runs again every tick for as long as the
        // session stays idle.
        let mut idle = Idle::default();
        let s = settings(Some(300), Some(600));

        assert_eq!(idle.tick(&s, Duration::from_secs(299)), Actions::default());
        assert_eq!(
            idle.tick(&s, Duration::from_secs(300)),
            Actions {
                lock: true,
                blank: false
            }
        );
        assert_eq!(idle.tick(&s, Duration::from_secs(400)), Actions::default());
        assert_eq!(
            idle.tick(&s, Duration::from_secs(600)),
            Actions {
                lock: false,
                blank: true
            }
        );
        assert_eq!(idle.tick(&s, Duration::from_secs(900)), Actions::default());
    }

    #[test]
    fn activity_rearms_both_and_reports_a_blanked_screen() {
        let mut idle = Idle::default();
        let s = settings(Some(1), Some(2));
        idle.tick(&s, Duration::from_secs(5));
        assert!(idle.blanked());

        // The one thing activity has to undo rather than merely reset.
        assert!(
            idle.activity(Activity::Deliberate),
            "the screens were off and must come back"
        );
        assert!(!idle.blanked());
        assert!(!idle.activity(Activity::Deliberate), "already awake");

        // And both deadlines can fire again.
        assert_eq!(
            idle.tick(&s, Duration::from_secs(5)),
            Actions {
                lock: true,
                blank: true
            }
        );
    }

    #[test]
    fn an_inhibitor_holds_everything_off() {
        // And counts as activity, so releasing it starts the countdown again
        // rather than firing the instant it is released.
        let mut idle = Idle::default();
        let s = settings(Some(1), Some(1));
        idle.set_inhibited(true);
        assert_eq!(idle.tick(&s, Duration::from_secs(600)), Actions::default());

        idle.set_inhibited(false);
        assert_eq!(
            idle.tick(&s, Duration::from_secs(600)),
            Actions {
                lock: true,
                blank: true
            }
        );
    }

    #[test]
    fn a_forced_blank_is_undone_by_activity() {
        // Blanking on demand has to leave the same state the timer would, or
        // there is no way back short of a deadline that has already passed.
        let mut idle = Idle::default();
        idle.force_blank();
        assert!(idle.blanked());

        // The release of the chord first, which is what the grace is for, and
        // then a key somebody pressed at a dark screen.
        assert!(!idle.activity(Activity::Release));
        assert!(idle.activity(Activity::Deliberate));
        assert!(!idle.blanked());
    }

    #[test]
    fn a_press_at_a_dark_screen_wakes_it_at_once() {
        // The grace waits for the chord to come up, not for a stretch of wall
        // time: a fixed window means keys typed in the dark go into whatever
        // holds focus with nothing on screen to show for them.
        let mut idle = Idle::default();
        idle.force_blank();

        assert!(
            idle.activity(Activity::Deliberate),
            "a press had to wait out a clock"
        );
        assert!(!idle.blanked());
    }

    #[test]
    fn every_key_of_the_chord_may_come_up() {
        // A chord is three keys and three releases, and the second and third
        // are no more a wake than the first.
        let mut idle = Idle::default();
        idle.force_blank();

        assert!(!idle.activity(Activity::Release));
        assert!(!idle.activity(Activity::Release));
        assert!(idle.blanked());
    }

    #[test]
    fn a_release_at_a_deadline_blank_still_wakes() {
        // Nothing was pressed to get here, so there is no release in flight to
        // wait for and a hand coming off the keyboard is ordinary input.
        let mut idle = Idle::default();
        let s = settings(None, Some(1));
        idle.tick(&s, Duration::from_secs(5));
        assert!(idle.blanked());
        assert!(idle.activity(Activity::Release));
    }

    #[test]
    fn the_keystroke_that_blanked_does_not_immediately_unblank() {
        // `blank` is reachable from a chord, and a chord is at least a press
        // and a release. Without the grace the release is activity, activity
        // wakes the screens, and the binding looks like a dead key — which is
        // the whole reason the C build carries `BLANK_GRACE_USEC`.
        let mut idle = Idle::default();
        idle.force_blank();

        assert!(
            !idle.activity(Activity::Release),
            "the release woke the screens back up"
        );
        assert!(idle.blanked(), "and it cleared the flag on the way past");
    }

    #[test]
    fn a_lock_delay_defaults_to_off_and_clamps_nonsense() {
        // Off unless asked for, like the deadlines: without an explicit
        // opt-in a lock is immediate, and a negative typo reads as off
        // rather than a duration panic.
        let mut s = settings(None, None);
        assert_eq!(s.delay(), None);
        s.lock_delay = Some(0);
        assert_eq!(s.delay(), None);
        s.lock_delay = Some(-5);
        assert_eq!(s.delay(), None);
        s.lock_delay = Some(10);
        assert_eq!(s.delay(), Some(Duration::from_secs(10)));
        assert!(
            !Settings::default().wanted(),
            "the delay alone must not start the idle timers"
        );
    }

    #[test]
    fn the_sleep_lock_follows_the_idle_lock_policy() {
        // The deck writes lock_after = 0 — a handheld has nothing to hide —
        // and a suspend must not lock it any more than an idle minute does.
        // A desktop with the deadline on locks before sleep; blanking alone
        // is not a lock policy, and a negative typo reads as off.
        assert!(!Settings::default().locks());
        assert!(!settings(Some(0), Some(900)).locks());
        assert!(!settings(Some(-5), None).locks());
        assert!(
            !settings(None, Some(120)).locks(),
            "blanking is not locking"
        );
        assert!(settings(Some(120), Some(120)).locks());
    }

    #[test]
    fn a_deliberate_act_during_the_black_phase_cancels_the_lock() {
        // The whole point of the delay: ten seconds of darkness is a
        // forgiveness window, not a countdown to an inevitable lock.
        // Activity cancels without re-arming — the deadlines restart from
        // this act, and the delayed lock never fires on its own.
        let mut idle = Idle::default();
        idle.force_blank();
        idle.arm_lock();
        assert!(idle.lock_pending());

        assert!(
            idle.activity(Activity::Deliberate),
            "a cancelled delay must wake the outputs like a blank"
        );
        assert!(!idle.lock_pending(), "and the pending lock must be gone");
        assert!(!idle.blanked());

        // The stranded tick afterwards (orphaned by the cancel) must not
        // lock anything: pending is false, so the caller treats it as a
        // no-op — which is the contract this test pins down.
        let s = settings(Some(3600), None);
        assert_eq!(idle.tick(&s, Duration::from_secs(5)), Actions::default());
    }

    #[test]
    fn the_lock_chords_release_does_not_cancel_the_delay() {
        // A lock asked for by chord arrives with its release in flight.
        // Cancelling on that release would get a black flicker and no lock,
        // the same race `awaiting_release` exists for on the blank.
        let mut idle = Idle::default();
        idle.force_blank();
        idle.arm_lock();

        assert!(!idle.activity(Activity::Release));
        assert!(
            idle.lock_pending(),
            "the chord's release must not cancel its own lock"
        );
    }

    #[test]
    fn rearming_restarts_the_deadlines_without_waking_anything() {
        // The policy changed under a desk that has been quiet for an hour:
        // the deadlines start from now, so a deadline turned on at runtime
        // gets a full period rather than firing on the next tick off the
        // last input — but nothing is woken, so a desk that is blanked
        // stays blanked.
        let mut idle = Idle::default();
        let s = settings(None, Some(1));
        idle.tick(&s, Duration::from_secs(5));
        assert!(idle.blanked());

        idle.rearm();
        assert!(idle.blanked(), "a re-armed desk stays blanked");
        assert!(
            idle.elapsed() < Duration::from_secs(1),
            "the deadlines are measured from the re-arm, not the last input"
        );
    }

    #[test]
    fn a_deadline_blank_wakes_on_the_first_input() {
        // The asymmetry is the point: no keystroke asked for this one, so
        // there is no release in flight and nothing to wait out. Sharing the
        // grace here would mean a screen that stays black for half a second
        // after the mouse has already moved.
        let mut idle = Idle::default();
        let s = settings(None, Some(1));
        assert_eq!(
            idle.tick(&s, Duration::from_secs(5)),
            Actions {
                lock: false,
                blank: true
            }
        );
        assert!(
            idle.activity(Activity::Deliberate),
            "the deadline's blank made the user wait"
        );
        assert!(!idle.blanked());
    }

    /// A bus peer's simulated activity does not cancel a lock delay.
    ///
    /// The lock delay was armed and the screens stood black for it; a
    /// background process calling `SimulateUserActivity` used to clear the
    /// pending lock through `activity`'s contract, and the session never
    /// locked. The countdown survives the call and the tick still locks.
    #[test]
    fn a_simulated_activity_does_not_cancel_a_lock_delay() {
        let mut idle = Idle::default();
        idle.arm_lock();
        idle.force_blank();

        // The lock stays pending; the blank is a wake, which is the part a
        // genuine presence means.
        assert!(idle.simulate_activity(), "the black screen wakes");
        assert!(!idle.blanked());
        assert!(idle.lock_pending(), "the countdown is still running");

        // And an ordinary deliberate act still cancels, which is the path
        // the user cancelling at the black screen takes.
        assert!(idle.activity(Activity::Deliberate), "waking the blank");
        assert!(!idle.lock_pending(), "the user cancelled it");
    }

    /// And a simulated activity is not the release-swallowing path: it wakes
    /// a forced blank the same way a chord's release would not, because the
    /// program asked for a person.
    #[test]
    fn a_simulated_activity_wakes_a_forced_blank() {
        let mut idle = Idle::default();
        idle.force_blank();
        assert!(idle.simulate_activity(), "somebody says they are there");
        assert!(!idle.blanked());
        // Nothing pending to distinguish this from an ordinary wake.
        assert!(!idle.activity(Activity::Deliberate), "already awake");
    }

    /// The bus path uses the simulated half, not the whole contract.
    ///
    /// Checked against the source because the wire path needs a live loop:
    /// `SimulateUserActivity` reached `activity(Deliberate)`, whose contract
    /// includes clearing `pending_lock` — and any process on the session bus
    /// could abort a lock delay the user started by hand with one call.
    #[test]
    fn the_screensaver_bus_path_does_not_cancel_a_lock() {
        let source = include_str!("main.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("let Event::Msg(crate::inhibit::Message::Activity) = event")
            .expect("the screensaver activity handler");
        let end = start
            + source[start..]
                .find("inserting the inhibit source")
                .expect("the end of the handler");
        let body = &source[start..end];
        assert!(
            body.contains("state.idle.simulate_activity()"),
            "SimulateUserActivity must not cancel a pending lock"
        );
        assert!(
            !body.contains("idle.activity("),
            "the bus path must not take activity's whole contract"
        );
    }

    /// A policy that arrives under an idle desk gives its deadline a whole
    /// period, not the hour it was not watching.
    ///
    /// `apply_idle_settings` re-arms on every change it makes — a
    /// `config.idle` patch, a file reload, a changed lock command. Without
    /// that anchor the first tick after the change reads an hour of quiet and
    /// locks the session on a desk somebody is sitting at; with it, the new
    /// deadline gets its own full period from the change.
    #[test]
    fn a_config_change_gives_its_deadline_a_full_period() {
        let s = settings(Some(300), Some(600));

        // The bug, stated: the same hour of quiet with no re-arm fires both
        // deadlines on the first tick that looks.
        let mut stale = Idle::default();
        quiet_for(&mut stale, 3600);
        assert_eq!(
            stale.tick(&s, stale.elapsed()),
            Actions {
                lock: true,
                blank: true
            },
            "without a re-arm both deadlines fire off the stale anchor"
        );

        // Re-armed, as `apply_idle_settings` does it: nothing at all.
        let mut idle = Idle::default();
        quiet_for(&mut idle, 3600);
        idle.rearm();
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());

        // And the whole period, not merely the next tick: a second short of
        // the lock deadline is still nothing, and the blank keeps its own.
        quiet_for(&mut idle, 299);
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());
        quiet_for(&mut idle, 300);
        assert_eq!(
            idle.tick(&s, idle.elapsed()),
            Actions {
                lock: true,
                blank: false
            }
        );
        quiet_for(&mut idle, 600);
        assert_eq!(
            idle.tick(&s, idle.elapsed()),
            Actions {
                lock: false,
                blank: true
            }
        );
    }

    /// A deadline switched off and back on is two changes, and each re-arms.
    ///
    /// A deadline that fired the moment it was switched back on would be
    /// reading the anchor from before it was switched off — the same stale
    /// `since` the re-arm exists for, with the switch standing in for the
    /// change of policy.
    #[test]
    fn a_deadline_turned_off_and_on_again_does_not_fire_at_once() {
        let mut idle = Idle::default();
        let off = Settings::default();
        let on = settings(Some(60), Some(120));

        // An hour of quiet with nothing asked for: nothing fires, and the
        // tick does not even reach the deadlines.
        quiet_for(&mut idle, 3600);
        assert!(!off.wanted());
        assert_eq!(idle.tick(&off, idle.elapsed()), Actions::default());

        // ...switched off, as `apply_idle_settings` applies it...
        idle.rearm();
        assert_eq!(idle.tick(&off, idle.elapsed()), Actions::default());

        // ...and back on, which re-arms again. Nothing fires yet.
        idle.rearm();
        assert_eq!(idle.tick(&on, idle.elapsed()), Actions::default());

        // The deadline is satisfied only by its own full period.
        quiet_for(&mut idle, 59);
        assert_eq!(idle.tick(&on, idle.elapsed()), Actions::default());
        quiet_for(&mut idle, 60);
        assert_eq!(
            idle.tick(&on, idle.elapsed()),
            Actions {
                lock: true,
                blank: false
            }
        );
    }

    /// An inhibitor cancels the deadline it lands on, and the release starts
    /// the countdown over.
    ///
    /// The hold may go up and come down between two ticks — a client that
    /// grabs one for a short playback, or one that dies and has its hold
    /// reaped before the next tick. Re-anchoring on the hold's own edges is
    /// what makes that work; re-anchoring in `tick` would need a tick to have
    /// landed while the hold stood, and the last one before it is exactly the
    /// stale anchor that fires the instant the film stops.
    #[test]
    fn an_inhibitor_cancels_the_pending_deadline_and_rearms_on_release() {
        let s = settings(Some(60), Some(120));
        let mut idle = Idle::default();
        quiet_for(&mut idle, 3600);

        idle.set_inhibited(true);
        assert!(
            idle.elapsed() < Duration::from_secs(1),
            "the hold has to cancel the deadline it landed on"
        );

        // No tick ran while the hold stood. Releasing it still leaves the
        // deadline a full period out rather than the held hour in.
        idle.set_inhibited(false);
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());

        quiet_for(&mut idle, 59);
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());
        quiet_for(&mut idle, 60);
        assert_eq!(
            idle.tick(&s, idle.elapsed()),
            Actions {
                lock: true,
                blank: false
            }
        );
        quiet_for(&mut idle, 120);
        assert_eq!(
            idle.tick(&s, idle.elapsed()),
            Actions {
                lock: false,
                blank: true
            }
        );
    }

    /// A hold that stands through ticks leaves nothing to fire on the way out.
    #[test]
    fn a_standing_inhibitor_holds_the_deadline_across_ticks() {
        let s = settings(Some(1), Some(2));
        let mut idle = Idle::default();
        idle.set_inhibited(true);
        for _ in 0..3 {
            quiet_for(&mut idle, 600);
            assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());
        }
        // The release is a fresh period, so even a one-second deadline has
        // not run out on the tick that notices the hold is gone.
        idle.set_inhibited(false);
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());
    }

    /// Reporting the same hold again is not a change, and must not re-arm.
    ///
    /// `refresh_idle_inhibit` reports its answer once a tick, and a clock
    /// restarted on every report would keep the deadlines from ever running.
    #[test]
    fn reporting_the_same_hold_does_not_restart_the_clock() {
        let mut idle = Idle::default();
        idle.set_inhibited(true); // a hold appears...
        idle.set_inhibited(false); // ...and goes
        quiet_for(&mut idle, 600);
        for _ in 0..3 {
            // What the refresh says each tick on a desk nothing is holding.
            idle.set_inhibited(false);
        }
        assert!(
            idle.elapsed() >= Duration::from_secs(600),
            "an unchanged hold restarted the clock"
        );
    }

    /// The lid and the idle deadline are two ways to the same dark screen, and
    /// neither may fire the other's action early or twice.
    ///
    /// The lid's blank is `force_blank`, not the blank deadline: it arrives
    /// with a release in flight and it must not pull the lock deadline — which
    /// is measured from the last input — any earlier than its own mark. A
    /// screen the lid has already darkened must not be darkened again at the
    /// blank deadline either.
    #[test]
    fn the_lid_and_the_idle_deadline_do_not_stack_into_an_early_fire() {
        let s = settings(Some(3600), Some(600));
        let mut idle = Idle::default();

        // The lid comes down a second before the blank deadline.
        quiet_for(&mut idle, 599);
        idle.force_blank();
        assert!(idle.blanked());
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());

        // The blank deadline arrives on a screen that is already dark: no
        // second blank, and no lock an hour early.
        quiet_for(&mut idle, 600);
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());
        assert!(idle.blanked(), "the lid's blank is the one in force");

        // The lock deadline still waits for its own mark, then fires once.
        quiet_for(&mut idle, 3599);
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default());
        quiet_for(&mut idle, 3600);
        assert_eq!(
            idle.tick(&s, idle.elapsed()),
            Actions {
                lock: true,
                blank: false
            }
        );
        assert_eq!(idle.tick(&s, idle.elapsed()), Actions::default(), "once");

        // And the first deliberate input undoes the lid's blank, which is the
        // way out of both hazards.
        assert!(idle.activity(Activity::Deliberate));
        assert!(!idle.blanked());
    }
}
