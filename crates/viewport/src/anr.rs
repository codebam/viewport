// SPDX-License-Identifier: GPL-3.0-or-later
//
// misc:enable_anr_dialog — a window that stops responding.
//
// The compositor pings the client behind each mapped xdg window on a timer.
// The ping is `xdg_wm_base`'s, and it belongs to the client rather than the
// window: Smithay keeps one pending ping per `ShellClient` and refuses a
// second with `PingAlreadyPending`. So a round asks each client once, through
// one of its windows, and that window is the one a dialog names. Smithay
// checks the pong's serial and hands it back as
// `XdgShellHandler::client_pong`; a window whose pong is overdue is flagged
// and the shell asked to show a wait-or-force-quit dialog. The force quit is
// Smithay's own `ShellClient::unresponsive`, which posts the `xdg_wm_base`
// unresponsive error and disconnects the client — the protocol's answer to a
// window that will not answer, rather than a signal sent behind its back.
//
// No round runs while the session is locked. Nothing on a lock screen can
// answer a dialog (and `anr_resolve` refuses the force quit there), so the
// only thing a round could do behind a lock is wake every client once a
// second.
//
// Only xdg windows are pinged: the ping/pong liveness contract is
// `xdg_wm_base`'s. An X11 window has no such ping, so it is left alone.
//
// The dialog is a question, so silence must never be read as the destructive
// answer: a flag that nobody answers is resolved as "wait" after
// [`ANR_GRACE`]. Waiting is also what a merely slow client needs — under load
// a browser's main thread can stall for longer than [`ANR_TIMEOUT`] and still
// come back, and the ping it never answered stays pending at the client, so
// its pong clears the flag however late it arrives.
//
// The flag is replayed on `view.query`, so a shell that reloads — or a shell
// process that is restarted — is told about a dialog that was up before it
// existed. Without that it is gone for good: nothing else asks the shell about
// a window that is already flagged.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::shell::xdg::ShellClient;
use smithay::wayland::shell::PingError;

use crate::state::ViewportState;
use viewport_ipc::Event;

/// How often to ping, and how long a pong may take before a window is called
/// unresponsive. A second between pings is gentle enough not to wake a desk
/// that is idle; five seconds is long enough that a busy client — a compile,
/// a load — is not mistaken for a dead one.
const PING_INTERVAL: Duration = Duration::from_secs(1);
const ANR_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the dialog may stay up unanswered before the compositor answers it
/// itself, as "wait".
///
/// The only safe reading of a question nobody answered is the one that leaves
/// the client alone: a window must never be force-closed by inaction. Ten
/// seconds is long enough to read the card and pick Force Quit deliberately,
/// and short enough that a window which recovered from its stall does not keep
/// the dialog — and the keyboard with it — over a desk somebody has gone back
/// to using.
const ANR_GRACE: Duration = Duration::from_secs(10);

/// Whether a round asks anything at all.
///
/// A disabled policy has nothing to ask, and a locked session has nobody to
/// ask: see the module comment. Both leave the same state behind, so both are
/// handled by [`anr_policy_off`].
fn anr_round_runs(enabled: bool, locked: bool) -> bool {
    enabled && !locked
}

/// Which of one client's windows decides its round.
///
/// The client has at most one ping outstanding, so a window already flagged or
/// waiting on a pong decides for all of them: choosing a different window
/// would send a ping the client cannot accept and would move the dialog from
/// window to window. Otherwise the first of the client's windows that is up is
/// named, so the dialog keeps naming the same one and names something on
/// screen.
fn anr_representative(
    ids: &[u32],
    pending: &HashMap<u32, Instant>,
    flagged: &HashMap<u32, Instant>,
) -> Option<u32> {
    ids.iter()
        .copied()
        .find(|id| flagged.contains_key(id))
        .or_else(|| ids.iter().copied().find(|id| pending.contains_key(id)))
        .or_else(|| ids.first().copied())
}

/// What one ping round should do with one window.
///
/// The whole policy lives in [`anr_step`]: the round only carries it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnrStep {
    /// Nothing is outstanding: ping it and start waiting on the pong.
    Ping,
    /// Its ping is still inside the grace period — a slow client, not a dead
    /// one.
    Wait,
    /// The pong is overdue: flag the window and tell the shell, once.
    Flag,
    /// Already flagged and still inside the dialog's grace period: the shell
    /// has the question up, and nothing else is announced. No ping goes out
    /// either — Smithay refuses a second one while the unanswered ping is
    /// held, and that older ping is the recovery probe: its pong clears the
    /// flag however late it arrives.
    Flagged,
    /// Flagged for longer than the dialog's grace period and still no pong:
    /// nobody answered, so the compositor answers "wait" for itself.
    AutoWait,
}

/// The decision for one window in one ping round.
///
/// `now`, `timeout` and `grace` are passed in rather than read here so the
/// transitions can be exercised without a `ViewportState` or a real clock.
/// `saturating_` guards the "sent in the future" case rather than panicking on
/// it.
fn anr_step(
    flagged_at: Option<Instant>,
    pending: Option<Instant>,
    now: Instant,
    timeout: Duration,
    grace: Duration,
) -> AnrStep {
    if let Some(at) = flagged_at {
        // The dialog has had its say: past the grace the silence is taken as
        // "wait" rather than held against the window forever.
        return if now.saturating_duration_since(at) >= grace {
            AnrStep::AutoWait
        } else {
            AnrStep::Flagged
        };
    }
    match pending {
        Some(sent) if now.saturating_duration_since(sent) >= timeout => AnrStep::Flag,
        Some(_) => AnrStep::Wait,
        None => AnrStep::Ping,
    }
}

/// Whether a window is waiting on an answer after a ping attempt.
///
/// A ping that went out certainly is. So is one Smithay refused because the
/// client still has an unanswered ping (`PingAlreadyPending`): that refusal is
/// the same silence this watchdog exists for, and for a client that never
/// answers it is the *only* answer a later attempt can get — Smithay frees the
/// pending ping when the pong arrives, and a client that never pongs never
/// frees it. Dropping the window there is what would stop it ever being asked
/// about again: the shell's answer clears the flag, and nothing else asks.
///
/// Kept as a pure decision so both outcomes — watched, and not watched — can
/// be exercised without a `ViewportState`.
fn anr_waiting_on(sent: Result<(), PingError>) -> bool {
    match sent {
        Ok(()) | Err(PingError::PingAlreadyPending(_)) => true,
        // A ping that never left, for a reason that says nothing about the
        // client, is not an overdue pong. Only a dead surface lands here, and
        // there is no window left to ask about.
        Err(PingError::DeadSurface) => false,
    }
}

/// Whether a window is in the set a round polls.
///
/// Only mapped windows are considered at all — a window that is not mapped is
/// gone, and `detach_live_view` clears its tracking when it goes — and among
/// mapped windows, only a shown and un-minimized one is asked about: a hidden
/// or minimized window has nothing on screen to answer a dialog about, and
/// waking its client every second to keep asking would be the lock-screen
/// round's waste in miniature. The exclusion cuts both ways, which is the
/// point below: a window that leaves the set while flagged or waiting is
/// eased and dropped in [`anr_policy_off`]'s spirit (see `anr_tick`), not
/// left for a round that will never reach it again.
fn anr_in_round(view: &crate::views::View) -> bool {
    view.mapped && view.visible && !view.minimized
}

/// Turn the policy off: forget every outstanding ping and hand back the
/// windows whose dialog has to come down.
///
/// Dropping the pending pings is what stops a window from being flagged the
/// instant the policy is switched back on: a ping sent before the switch was
/// never answered, but it is not evidence of silence *after* it.
fn anr_policy_off(
    pending: &mut HashMap<u32, Instant>,
    flagged: &mut HashMap<u32, Instant>,
) -> Vec<u32> {
    pending.clear();
    let resolved = flagged.keys().copied().collect();
    flagged.clear();
    resolved
}

/// A pong arrived for `id`: stop waiting on its ping, and report whether a
/// dialog was up — the caller resolves it exactly once.
fn anr_ack(
    pending: &mut HashMap<u32, Instant>,
    flagged: &mut HashMap<u32, Instant>,
    id: u32,
) -> bool {
    pending.remove(&id);
    flagged.remove(&id).is_some()
}

/// The windows a round must ease and drop because they left the polled set:
/// tracked in `pending` or `flagged`, but no longer in the round.
///
/// A flagged window the round never reaches again is worse than a stale
/// ping: its grace never expires, so the dialog and its keyboard trap stay up
/// over whatever the user is doing now, and `replay_anr` resurrects the card
/// on every `view.query` for a window that may be days hidden. A pending ping
/// left behind is the stale evidence `anr_policy_off` already refuses: shown
/// again long after it was sent, it would flag the window the instant it
/// comes back, for silence that happened while nobody was asking about it.
/// Both are therefore resolved like the policy going off — the dialog taken
/// down, the ping forgotten — and the window is asked afresh when it is shown
/// again. Pure, so the set and its reasons can be exercised without a
/// `ViewportState`: the caller passes the ids still in the round.
///
/// A window already gone from `views` entirely is `detach_live_view`'s to
/// clear, and clears it there; this sweep is for windows that stayed and
/// merely left the set.
fn anr_left_round(
    pending: &HashMap<u32, Instant>,
    flagged: &HashMap<u32, Instant>,
    in_round: &std::collections::HashSet<u32>,
) -> Vec<u32> {
    let mut left: Vec<u32> = pending
        .keys()
        .chain(flagged.keys())
        .filter(|id| !in_round.contains(*id))
        .copied()
        .collect();
    left.sort_unstable();
    left.dedup();
    left
}

impl ViewportState {
    /// Arm the ping timer once, at startup. It ticks whether or not the
    /// dialog is enabled; `anr_tick` is a no-op when it is off, so turning the
    /// policy on later needs no second timer.
    pub fn arm_anr_timer(&mut self) {
        if let Err(e) = self.loop_handle.insert_source(
            Timer::from_duration(PING_INTERVAL),
            move |_, _, state| {
                state.anr_tick();
                TimeoutAction::ToDuration(PING_INTERVAL)
            },
        ) {
            tracing::warn!("could not arm the ANR ping timer: {e}");
        }
    }

    /// One ping round: ask each client once whether it is still answering,
    /// flag the windows whose pong is overdue, and answer for a dialog that
    /// nobody did.
    pub fn anr_tick(&mut self) {
        if !anr_round_runs(self.anr_enabled, self.locked) {
            // Draining while no round runs: flagged windows get their dialog
            // taken down, and pending pings do not survive to flag instantly
            // when rounds resume — a window that was never asked while the
            // policy was off or the session was locked has proved nothing
            // about now.
            for id in anr_policy_off(&mut self.anr_pending, &mut self.anr_flagged) {
                self.notify(&Event::ViewAnrResolved { id });
            }
            return;
        }
        let now = Instant::now();
        // Grouped by client first: the ping is the client's, so pinging each
        // of its windows would have all but the first refused with
        // `PingAlreadyPending`, and whichever window won that race would be
        // the only one ever flagged.
        let mut polls: Vec<(ShellClient, Vec<u32>)> = Vec::new();
        let mut in_round: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for view in self.views.iter() {
            if !anr_in_round(view) {
                continue;
            }
            in_round.insert(view.id);
            let Some(client) = view.window.toplevel().map(|toplevel| toplevel.client()) else {
                continue;
            };
            match polls.iter_mut().find(|(polled, _)| *polled == client) {
                Some((_, ids)) => ids.push(view.id),
                None => polls.push((client, vec![view.id])),
            }
        }

        // Ease and drop whatever left the polled set — hidden, minimized, or
        // X11 (no toplevel, so never polled) — while it was being watched.
        // The rounds below only ever reach windows still in the set, so a
        // flag left here would never see its grace expire: the dialog would
        // stay up, holding the keyboard, over whatever the user is doing now,
        // and `replay_anr` would raise it again on every `view.query`. A
        // pending ping left here is the same stale evidence the disabled and
        // locked rounds already drain: shown again long after it was sent, it
        // would flag the window on sight. Resolved like the policy going off —
        // dialog down, ping forgotten — and asked afresh when shown again.
        // One `view.anr_resolved` per flagged window, none for a mere ping.
        for id in anr_left_round(&self.anr_pending, &self.anr_flagged, &in_round) {
            let was_flagged = anr_ack(&mut self.anr_pending, &mut self.anr_flagged, id);
            if was_flagged {
                tracing::debug!("view {id} left the ANR round: leaving it be");
                self.notify(&Event::ViewAnrResolved { id });
            }
        }

        for (_client, ids) in polls {
            let Some(id) = anr_representative(&ids, &self.anr_pending, &self.anr_flagged) else {
                continue;
            };
            let step = anr_step(
                self.anr_flagged.get(&id).copied(),
                self.anr_pending.get(&id).copied(),
                now,
                ANR_TIMEOUT,
                ANR_GRACE,
            );
            match step {
                // A dialog is up, or the client is still inside its grace
                // period on the ping it was sent.
                AnrStep::Flagged | AnrStep::Wait => {}
                AnrStep::Flag => {
                    self.anr_pending.remove(&id);
                    self.anr_flagged.insert(id, now);
                    self.notify_anr(id);
                }
                // Nobody answered the dialog. Take it down as "wait" — the
                // answer that leaves the client alone — and ask the window
                // again, so a client that has come back is asked afresh
                // instead of sitting under a question nobody will answer.
                AnrStep::AutoWait => {
                    self.anr_flagged.remove(&id);
                    tracing::debug!("view {id} was not answered: leaving it be");
                    self.notify(&Event::ViewAnrResolved { id });
                    self.anr_ping(id, now);
                }
                AnrStep::Ping => self.anr_ping(id, now),
            }
        }
    }

    /// Ask `id` whether it is alive, and start (or restart) the wait on its
    /// answer. Shared by the ordinary round and by the grace expiry, which is
    /// the same ask after an unanswered dialog.
    fn anr_ping(&mut self, id: u32, now: Instant) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let Some(toplevel) = view.window.toplevel() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        // A refusal because an earlier ping is still unanswered is the same
        // silence; only a ping that never left for a reason that says nothing
        // about the client is not waited on.
        if anr_waiting_on(toplevel.client().send_ping(serial)) {
            self.anr_pending.insert(id, now);
        }
    }

    /// A client answered its ping. Clear its windows' waiting pongs, and take
    /// down the dialog of any that had been flagged: it is responding again.
    pub fn anr_pong(&mut self, client: &ShellClient) {
        let ids: Vec<u32> = self
            .views
            .iter()
            .filter(|v| v.window.toplevel().is_some_and(|t| &t.client() == client))
            .map(|v| v.id)
            .collect();
        for id in ids {
            if anr_ack(&mut self.anr_pending, &mut self.anr_flagged, id) {
                self.notify(&Event::ViewAnrResolved { id });
            }
        }
    }

    /// The shell's answer to the dialog: `"quit"` forces the client closed,
    /// `"wait"` leaves it be. Either way the flag is cleared, so a window that
    /// stays quiet is asked about again on a later round rather than once.
    pub fn anr_resolve(&mut self, id: u32, action: &str) {
        anr_ack(&mut self.anr_pending, &mut self.anr_flagged, id);
        // Force-quit disconnects the whole client; refuse it while the
        // session is locked, as `ViewClose` is refused there. The flag is
        // still cleared above so the dialog does not linger.
        if action == "quit" && !self.locked {
            if let Some(toplevel) = self.views.get(id).and_then(|v| v.window.toplevel()) {
                if let Err(e) = toplevel.client().unresponsive() {
                    tracing::debug!("ANR force quit of view {id}: {e:?}");
                }
            }
        }
    }

    /// Tell the shell about every window currently flagged, again.
    ///
    /// The flag lives here, not in the page, so a page that has just started —
    /// a reload, or a shell process that was restarted — knows nothing about a
    /// dialog that was up before it replaced the old one. `view.query` is how
    /// such a page asks for the state it missed, and a flagged window replayed
    /// with everything else is the only way that dialog comes back: the window
    /// is still flagged and still not answering, and the shell would otherwise
    /// never be asked about it again.
    ///
    /// Only a window still in the round is replayed. A flagged window that has
    /// since hidden or minimized is eased by the next round (see `anr_tick`),
    /// but a `view.query` may beat that round to it — replaying it would raise
    /// a dialog for a window with nothing on screen, the very trap the sweep
    /// exists to take down. Such a replay is resolved instead, so a shell that
    /// still has the card up (it started before the window hid) is told to take
    /// it down rather than left believing it.
    ///
    /// Sorted so a page replaying several dialogs gets them in a stable order.
    pub fn replay_anr(&mut self) {
        self.replay_anr_to(0);
    }

    /// The same, answered to one asker alone: `view.query` from a socket
    /// client replayed every flagged dialog to the shell as well, so any
    /// client allowed a read-only query could make cards reappear on the
    /// desktop.
    pub(crate) fn replay_anr_to(&mut self, client: u64) {
        let mut flagged: Vec<u32> = self.anr_flagged.keys().copied().collect();
        flagged.sort_unstable();
        for id in flagged {
            let in_round = self.views.get(id).is_some_and(anr_in_round);
            if in_round {
                self.notify_anr_to(client, id);
            } else if anr_ack(&mut self.anr_pending, &mut self.anr_flagged, id) {
                tracing::debug!("view {id} left the ANR round: leaving it be");
                self.answer(client, &Event::ViewAnrResolved { id });
            }
        }
    }

    /// The event one flagged window's dialog is raised with, if it still
    /// exists.
    fn anr_event(&self, id: u32) -> Option<Event> {
        let view = self.views.get(id)?;
        Some(Event::ViewAnr {
            id,
            app_id: view.app_id(),
            title: view.title(),
        })
    }

    /// Tell one listener (or everything, for client zero) a window has
    /// stopped responding, so it can ask whether to wait or force quit.
    fn notify_anr_to(&mut self, client: u64, id: u32) {
        let Some(event) = self.anr_event(id) else {
            return;
        };
        tracing::info!("view {id} is not responding to ping");
        self.answer(client, &event);
    }

    /// Tell the shell a window has stopped responding, so it can ask whether
    /// to wait or force quit.
    fn notify_anr(&mut self, id: u32) {
        self.notify_anr_to(0, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Switching the policy off has to leave nothing behind: no outstanding
    /// ping (which would flag a window the moment the policy comes back on)
    /// and no lingering dialog (one `view.anr_resolved` per flagged window,
    /// drained so a second disabled tick cannot repeat it).
    #[test]
    fn policy_off_clears_pings_and_resolves_each_flagged_window_once() {
        let now = Instant::now();
        let mut pending = HashMap::from([(1, now), (2, now)]);
        let mut flagged = HashMap::from([(3, now), (4, now)]);

        let mut resolved = anr_policy_off(&mut pending, &mut flagged);
        resolved.sort_unstable();
        assert_eq!(resolved, vec![3, 4], "one resolve per flagged window");
        assert!(
            pending.is_empty(),
            "pending pings must not survive the policy"
        );
        assert!(
            flagged.is_empty(),
            "the drain is what stops a repeat resolve"
        );

        // Still disabled on the next tick: nothing left to resolve, so no
        // duplicate `view.anr_resolved` for the same dialog.
        assert!(anr_policy_off(&mut pending, &mut flagged).is_empty());
    }

    /// A window that never answers is flagged once and then left alone — not
    /// re-announced every second — while a client that is merely slow is only
    /// ever waited on.
    #[test]
    fn an_overdue_pong_is_flagged_exactly_once() {
        let id = 7;
        let start = Instant::now();
        let mut pending = HashMap::new();
        let mut flagged = HashMap::new();

        // Round one: nothing outstanding, so the window is pinged.
        assert_eq!(
            anr_step(
                flagged.get(&id).copied(),
                pending.get(&id).copied(),
                start,
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Ping
        );
        pending.insert(id, start);

        // Inside the deadline it is a slow client, not a dead one.
        assert_eq!(
            anr_step(
                None,
                pending.get(&id).copied(),
                start + ANR_TIMEOUT / 2,
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Wait
        );

        // Drive the round the way `anr_tick` does, a ping interval at a time,
        // for five times the deadline: exactly one flag, on the round the
        // deadline is reached, and never again while the grace runs.
        let mut flags = 0;
        let mut at = start;
        while at <= start + ANR_TIMEOUT * 5 {
            match anr_step(
                flagged.get(&id).copied(),
                pending.get(&id).copied(),
                at,
                ANR_TIMEOUT,
                ANR_GRACE,
            ) {
                AnrStep::Flag => {
                    flags += 1;
                    pending.remove(&id);
                    flagged.insert(id, at);
                }
                AnrStep::Ping => panic!("a flagged window must not be pinged again at {at:?}"),
                AnrStep::Wait | AnrStep::Flagged | AnrStep::AutoWait => {}
            }
            at += PING_INTERVAL;
        }
        assert_eq!(flags, 1, "one dialog, not one per ping round");
        assert!(flagged.contains_key(&id));
        assert!(
            !pending.contains_key(&id),
            "the local deadline is dropped; Smithay still holds the ping it cannot beat"
        );
    }

    /// A flag is not the end of the watch.
    ///
    /// The shell's answer clears the flag, and the next round wants to ping
    /// again — but Smithay still holds the ping the client never answered and
    /// refuses a second one. The refusal is the same silence, so the deadline
    /// has to start on it: otherwise nothing is ever waited on, the window is
    /// never flagged again, and the shell is never asked about it again.
    #[test]
    fn a_refused_ping_re_arms_the_watch_after_the_answer() {
        use smithay::utils::Serial;

        let id = 7;
        let now = Instant::now();
        // What a client that has not answered produces: every later attempt
        // is refused because the ping Smithay holds is still outstanding.
        let refused = || anr_waiting_on(Err(PingError::PingAlreadyPending(Serial::from(7))));
        assert!(refused(), "a refusal is silence, not an answer");

        // The ladder, round by round: the shell said "wait", so the flag comes
        // down with the dialog, and the refused ping re-arms the deadline.
        let mut pending = HashMap::from([(id, now)]);
        let mut flagged = HashMap::from([(id, now)]);
        assert!(
            anr_ack(&mut pending, &mut flagged, id),
            "the shell's answer takes the dialog down"
        );
        assert_eq!(
            anr_step(
                flagged.get(&id).copied(),
                pending.get(&id).copied(),
                now,
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Ping
        );
        pending.remove(&id);
        if refused() {
            pending.insert(id, now);
        }
        assert_eq!(
            anr_step(
                flagged.get(&id).copied(),
                pending.get(&id).copied(),
                now + ANR_TIMEOUT,
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Flag,
            "the window must be asked about again, not silently dropped"
        );
    }

    /// A dialog nobody answers is resolved as "wait" once its grace is up —
    /// never held against the window until somebody finds the card, and never
    /// force-quit. Eased, the window is an ordinary one again: it is pinged,
    /// not accused on the spot.
    #[test]
    fn an_unanswered_dialog_falls_back_to_wait_after_the_grace() {
        let flagged_at = Instant::now();
        let still_up = |offset: Duration| {
            anr_step(
                Some(flagged_at),
                None,
                flagged_at + offset,
                ANR_TIMEOUT,
                ANR_GRACE,
            )
        };

        assert_eq!(
            still_up(Duration::ZERO),
            AnrStep::Flagged,
            "the dialog is up while somebody may still answer it"
        );
        assert_eq!(
            still_up(ANR_GRACE - Duration::from_millis(1)),
            AnrStep::Flagged,
            "and stays up for the whole grace"
        );
        assert_eq!(
            still_up(ANR_GRACE),
            AnrStep::AutoWait,
            "past the grace, silence is answered as wait"
        );
        assert_eq!(
            still_up(ANR_GRACE * 100),
            AnrStep::AutoWait,
            "and stays answered: no window is left flagged forever"
        );

        // Once it has been eased there is no flag left, so the round asks the
        // window again instead of flagging it for a stall it may have
        // recovered from.
        assert_eq!(
            anr_step(
                None,
                None,
                flagged_at + ANR_GRACE * 100,
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Ping
        );
    }

    /// The pong of a flagged window takes its dialog down once. A second pong
    /// (or one for a window that was never flagged) must not resolve again —
    /// the shell would hide a dialog that is no longer there.
    #[test]
    fn a_matching_pong_resolves_the_dialog_once() {
        let id = 7;
        let mut pending = HashMap::from([(id, Instant::now())]);
        let mut flagged = HashMap::from([(id, Instant::now())]);

        assert!(
            anr_ack(&mut pending, &mut flagged, id),
            "answering a flagged window resolves its dialog"
        );
        assert!(flagged.is_empty());
        assert!(
            pending.is_empty(),
            "the answered ping is no longer waited on"
        );

        assert!(
            !anr_ack(&mut pending, &mut flagged, id),
            "no second resolve"
        );
        assert!(
            !anr_ack(&mut pending, &mut flagged, 99),
            "no stranger's dialog"
        );

        // Responding again means the next round starts over with a ping.
        assert_eq!(
            anr_step(
                None,
                pending.get(&id).copied(),
                Instant::now(),
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Ping
        );
    }

    /// A ping that Smithay refused because the client never answered the
    /// previous one is the same silence, and has to keep the window watched:
    /// the client that never pongs keeps that ping pending for good, so
    /// dropping the window on the refusal is what would stop it from ever
    /// being flagged — or asked about — again.
    #[test]
    fn a_refused_ping_still_counts_as_silence() {
        use smithay::utils::Serial;

        assert!(anr_waiting_on(Ok(())), "a ping that went out is waited on");
        assert!(
            anr_waiting_on(Err(PingError::PingAlreadyPending(Serial::from(7)))),
            "a refused ping is an unanswered one, not an answer"
        );
        assert!(
            !anr_waiting_on(Err(PingError::DeadSurface)),
            "a dead surface says nothing about the client"
        );
    }

    /// A ping sent before the policy was switched off was never answered, but
    /// that is not evidence of silence after it is switched back on: the stale
    /// deadline must not flag the window the instant the policy returns.
    #[test]
    fn re_enabling_does_not_flag_a_ping_sent_before_disable() {
        let id = 7;
        let sent = Instant::now();
        let later = sent + ANR_TIMEOUT * 10;
        let mut pending = HashMap::from([(id, sent)]);
        let mut flagged = HashMap::new();

        // This is the transition the clearing below has to prevent: across the
        // disable window, the stale ping reads as overdue.
        assert_eq!(
            anr_step(
                None,
                pending.get(&id).copied(),
                later,
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Flag
        );

        assert!(anr_policy_off(&mut pending, &mut flagged).is_empty());
        assert!(pending.is_empty(), "the policy must forget the stale ping");

        // Re-enabled long after: ping afresh instead of accusing a window
        // that was never asked while the policy was off.
        assert_eq!(
            anr_step(
                None,
                pending.get(&id).copied(),
                later,
                ANR_TIMEOUT,
                ANR_GRACE
            ),
            AnrStep::Ping
        );
    }

    /// A round asks nothing while the policy is off, and nothing while the
    /// session is locked: a locked desk has no dialog to answer and no reason
    /// to wake every client once a second.
    #[test]
    fn a_round_runs_only_when_enabled_and_unlocked() {
        assert!(anr_round_runs(true, false), "enabled and unlocked: ask");
        assert!(
            !anr_round_runs(true, true),
            "a locked session has nobody to ask"
        );
        assert!(
            !anr_round_runs(false, false),
            "a disabled policy has nothing to ask"
        );
        assert!(!anr_round_runs(false, true));
    }

    /// A client has one ping outstanding, so one of its windows decides its
    /// round: the flagged one, else the one waiting on a pong, else the first.
    /// Naming a window that carries neither would ask a client that already
    /// owes a pong and would move the dialog between windows.
    #[test]
    fn one_of_a_clients_windows_decides_its_round() {
        let now = Instant::now();
        let ids = [3, 4, 5];
        let empty_pending = HashMap::new();
        let empty_flagged = HashMap::new();

        // Nothing outstanding: the first window is named, and the same one
        // every round after it.
        assert_eq!(
            anr_representative(&ids, &empty_pending, &empty_flagged),
            Some(3)
        );

        // A ping outstanding on the third window is still the client's
        // outstanding ping: the round must not start over on the first.
        let pending = HashMap::from([(5, now)]);
        assert_eq!(anr_representative(&ids, &pending, &empty_flagged), Some(5));

        // A dialog is up for the second: it is the one to answer, so it wins
        // over both a wait and the default.
        let flagged = HashMap::from([(4, now)]);
        assert_eq!(anr_representative(&ids, &pending, &flagged), Some(4));

        // A client with no windows left decides nothing.
        assert_eq!(
            anr_representative(&[], &pending, &flagged),
            None,
            "an empty group has no round"
        );
    }

    /// The dialog coming down on its own is only worth anything if the shell
    /// is told: it is the page that draws the card and holds the keyboard with
    /// it. Eased without a `view.anr_resolved`, the card would stay over a
    /// window nobody is asking about any more, and every key meant for the app
    /// would land on it.
    #[test]
    fn an_eased_dialog_is_reported_to_the_shell() {
        let source = include_str!("anr.rs");
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = production.find("pub fn anr_tick(").expect("anr_tick");
        let rest = &production[start..];
        let end = rest
            .find("    /// Ask `id` whether it is alive")
            .expect("the end of anr_tick");
        let body = &rest[..end];

        let eased = body
            .split("AnrStep::AutoWait =>")
            .nth(1)
            .expect("the auto-wait arm");
        let arm = &eased[..eased.find("AnrStep::").unwrap_or(eased.len())];
        assert!(
            arm.contains("Event::ViewAnrResolved"),
            "an unanswered dialog must be taken down on the page"
        );
        assert!(
            arm.contains("anr_ping("),
            "and the window asked again, not dropped from the watchdog"
        );
    }

    /// The transitions above only mean something if the round is built out of
    /// them; a `ViewportState` cannot be built in a unit test, so the wiring is
    /// checked against the source, as the frame-clock walks are.
    #[test]
    fn the_ping_round_is_built_from_the_decision_under_test() {
        let source = include_str!("anr.rs");
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = production.find("pub fn anr_tick(").expect("anr_tick");
        let rest = &production[start..];
        let end = rest
            .find("    /// Ask `id` whether it is alive")
            .expect("the end of anr_tick");
        let body = &rest[..end];

        // The decision itself moved into the helper both the ordinary round
        // and the grace expiry call, so the pin follows it there.
        let ping_start = production.find("fn anr_ping(").expect("anr_ping");
        let ping_rest = &production[ping_start..];
        let ping_end = ping_rest
            .find("    /// A client answered its ping")
            .expect("the end of anr_ping");
        let ping_body = &ping_rest[..ping_end];

        assert!(
            body.contains("anr_step("),
            "the ping round must decide through `anr_step`"
        );
        assert!(
            body.contains("anr_ping("),
            "the round must ask through `anr_ping`"
        );
        assert!(
            ping_body.contains("anr_waiting_on("),
            "whether a window stays watched belongs to `anr_waiting_on`"
        );
        assert!(
            !ping_body.contains(".is_ok()"),
            "a refused ping is not the end of the watch; only `anr_waiting_on` may judge it"
        );
        assert!(
            body.contains("anr_policy_off("),
            "the round that asks nothing must clear through `anr_policy_off`"
        );
        assert!(
            body.contains("anr_round_runs("),
            "the locked and disabled cases belong to `anr_round_runs`"
        );
        assert!(
            body.contains("anr_representative("),
            "the round must decide per client through `anr_representative`"
        );
        assert_eq!(
            ping_body.matches("send_ping(").count(),
            1,
            "one ping per client: a second send would be refused"
        );
        assert!(
            !body.contains("duration_since("),
            "the deadline comparison belongs to `anr_step`"
        );
    }

    /// End to end over a real client: a window whose pong was overdue is
    /// flagged, and if nobody answers the dialog the round eases it as "wait"
    /// and asks the window again. Dropped from the watchdog instead — the flag
    /// kept and no ping sent — a window that had recovered would sit under a
    /// stale card, and one that had not would never be offered a force quit
    /// again.
    #[test]
    fn an_unanswered_dialog_is_eased_and_the_window_asked_again() {
        let mut h = crate::handlers::test_client::Harness::new("anr-grace");
        let (id, _surface, _xdg, _toplevel, _buffer) = h.create_and_map(400, 300, "anr-grace");
        h.layout(id, 400, 300, false);
        h.pump();

        // The window's ping went unanswered for longer than the deadline.
        h.state
            .anr_pending
            .insert(id, Instant::now() - ANR_TIMEOUT - Duration::from_millis(1));
        h.state.anr_tick();
        assert!(
            h.state.anr_flagged.contains_key(&id),
            "a window that missed its ping is flagged"
        );

        // Nobody answers the dialog; past the grace the compositor answers
        // "wait" for itself.
        h.state
            .anr_flagged
            .insert(id, Instant::now() - ANR_GRACE - Duration::from_millis(1));
        h.state.anr_tick();
        assert!(
            !h.state.anr_flagged.contains_key(&id),
            "a dialog nobody answers must come down as wait"
        );
        assert!(
            h.state.anr_pending.contains_key(&id),
            "and the window must be asked again"
        );

        // It is alive: it answers the ping that follows the grace, so the
        // stall it recovered from does not flag it a second time.
        h.pump();
        assert!(
            !h.state.anr_pending.contains_key(&id),
            "a live client answers the ping sent after the grace"
        );
        assert!(
            h.state.views.get(id).is_some(),
            "and the client was never force-quit"
        );
    }

    /// The tracked windows that are no longer in the round: both a flagged
    /// window and a merely-pending one, and only those.
    ///
    /// A flagged window left out is the finding: its grace never runs, because
    /// the round that would ease it never reaches it again. A pending ping left
    /// out is the same stale deadline the policy-off round already drops.
    #[test]
    fn tracked_windows_out_of_the_round_are_the_ones_to_ease() {
        use std::collections::HashSet;

        let now = Instant::now();
        let pending = HashMap::from([(1, now), (2, now), (3, now)]);
        let flagged = HashMap::from([(2, now), (4, now)]);

        // 1 and 4 stayed in the round; 2 (both pending and flagged) and 3
        // (pending only) left it.
        let in_round: HashSet<u32> = [1, 4].into_iter().collect();
        assert_eq!(
            anr_left_round(&pending, &flagged, &in_round),
            vec![2, 3],
            "each tracked window out of the round, once, in a stable order"
        );

        // Nothing tracked, nothing to ease; everything in the round, likewise.
        let empty_pending = HashMap::new();
        let empty_flagged = HashMap::new();
        assert!(anr_left_round(&empty_pending, &empty_flagged, &in_round).is_empty());
        let all_in: HashSet<u32> = [1, 2, 3, 4].into_iter().collect();
        assert!(anr_left_round(&pending, &flagged, &all_in).is_empty());
    }

    /// A flagged window that hides (or minimizes) before its grace is up is
    /// eased by the very next round and dropped from the watch, and a pending
    /// ping on a window that leaves the set is forgotten there too.
    ///
    /// Hidden, the round never evaluated it again: the flag sat past grace
    /// forever, the shell kept a card that trapped the keyboard, and
    /// `view.query` replayed it to every fresh page. The same for a stale
    /// ping: reshown long after it was sent, it would flag the window on
    /// sight for silence nobody had asked about since.
    #[test]
    fn a_flagged_window_that_leaves_the_round_is_eased_and_dropped() {
        let mut h = crate::handlers::test_client::Harness::new("anr-leaves-round");
        let (id, _surface, _xdg, _toplevel, _buffer) =
            h.create_and_map(400, 300, "anr-leaves-round");
        h.layout(id, 400, 300, false);
        h.pump();

        // Flagged, inside its grace: the dialog is up.
        h.state.anr_flagged.insert(id, Instant::now());
        // The shell hides the window (a workspace switch does the same), so
        // it is out of the polled set while the dialog is still up.
        h.state
            .handle_request(viewport_ipc::Request::ViewVisible { id, visible: false });
        h.state.anr_tick();
        assert!(
            !h.state.anr_flagged.contains_key(&id),
            "a flagged window out of the round must be eased, not left holding its dialog"
        );
        assert!(
            !h.state.anr_pending.contains_key(&id),
            "and dropped from the watch with the flag"
        );

        // Shown again, it is asked afresh — pinged, not flagged on sight for a
        // past nobody asked about while it was away.
        h.state
            .handle_request(viewport_ipc::Request::ViewVisible { id, visible: true });
        h.state.anr_tick();
        assert!(
            !h.state.anr_flagged.contains_key(&id),
            "a reshown window must not be flagged for silence while it was away"
        );
        assert!(
            h.state.anr_pending.contains_key(&id),
            "and it is asked again from a fresh ping"
        );

        // A pending ping is dropped the same way when its window leaves: the
        // stale deadline must not flag it the moment it comes back.
        h.state
            .handle_request(viewport_ipc::Request::ViewVisible { id, visible: false });
        h.state.anr_tick();
        assert!(
            !h.state.anr_pending.contains_key(&id),
            "a pending ping must not survive leaving the round"
        );
        assert!(
            !h.state.anr_flagged.contains_key(&id),
            "dropping a ping resolves no dialog that was never up"
        );
        h.state
            .handle_request(viewport_ipc::Request::ViewVisible { id, visible: true });
        h.state.anr_tick();
        assert!(
            !h.state.anr_flagged.contains_key(&id),
            "a reshown window must not be flagged for a stale ping"
        );
    }

    /// `view.query` replaying a flagged window that has since left the round
    /// must not resurrect its dialog: it is resolved in the reply instead, so
    /// a fresh page never raises a card for a window with nothing on screen,
    /// and a page that still has the card up is told to take it down.
    ///
    /// The query can beat the next ping round to the window, so the replay is
    /// where the guard has to live as well as in the round itself.
    #[test]
    fn a_replay_never_raises_a_dialog_for_a_window_out_of_the_round() {
        let mut h = crate::handlers::test_client::Harness::new("anr-replay-leaves");
        let (id, _surface, _xdg, _toplevel, _buffer) =
            h.create_and_map(400, 300, "anr-replay-leaves");
        h.layout(id, 400, 300, false);
        h.pump();

        h.state.anr_flagged.insert(id, Instant::now());
        h.state
            .handle_request(viewport_ipc::Request::ViewVisible { id, visible: false });
        // No ping round ran to ease it; the replay is the first to reach it.
        h.state.replay_anr();
        assert!(
            !h.state.anr_flagged.contains_key(&id),
            "the replay must ease a flag whose window left the round, not raise it again"
        );
        assert!(
            !h.state.anr_pending.contains_key(&id),
            "and forget its ping with the flag"
        );
    }

    /// The round only reaches windows still in the polled set, so easing the
    /// ones that left has to happen in the round itself, through the same
    /// helpers as the policy-off drain — a `ViewportState` cannot be built
    /// here, and the wiring is pinned on the source as above. The replay
    /// guard is pinned the same way, in `replay_anr`.
    #[test]
    fn the_round_and_the_replay_ease_what_left_the_polled_set() {
        let source = include_str!("anr.rs");
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = production.find("pub fn anr_tick(").expect("anr_tick");
        let rest = &production[start..];
        let end = rest
            .find("    /// Ask `id` whether it is alive")
            .expect("the end of anr_tick");
        let body = &rest[..end];

        assert!(
            body.contains("anr_in_round("),
            "the round must decide its polled set through `anr_in_round`"
        );
        assert!(
            body.contains("anr_left_round("),
            "the round must ease tracked windows that left the set through `anr_left_round`"
        );
        assert!(
            body.contains("Event::ViewAnrResolved"),
            "an eased window's dialog must be taken down on the page"
        );
        assert!(
            !body.contains("visible && !view.minimized"),
            "the polled-set test belongs to `anr_in_round`, not spelled inline"
        );

        let replay_start = production.find("pub fn replay_anr(").expect("replay_anr");
        let replay_rest = &production[replay_start..];
        let replay_end = replay_rest
            .find("    /// Tell the shell a window has stopped responding")
            .expect("the end of replay_anr");
        let replay_body = &replay_rest[..replay_end];
        assert!(
            replay_body.contains("anr_in_round)"),
            "the replay must not raise a dialog for a window out of the round"
        );
        assert!(
            replay_body.contains("Event::ViewAnrResolved"),
            "the replay resolves a flag whose window left the round"
        );
    }
}
