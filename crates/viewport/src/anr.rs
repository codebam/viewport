// SPDX-License-Identifier: GPL-3.0-or-later
//
// misc:enable_anr_dialog — a window that stops responding.
//
// The compositor pings each mapped xdg window on a timer. Smithay tracks the
// pending ping per client and checks the pong's serial, and hands the pong
// back as `XdgShellHandler::client_pong`; a window whose pong is overdue is
// flagged and the shell asked to show a wait-or-force-quit dialog. The force
// quit is Smithay's own `ShellClient::unresponsive`, which posts the
// `xdg_wm_base` unresponsive error and disconnects the client — the protocol's
// answer to a window that will not answer, rather than a signal sent behind
// its back.
//
// Only xdg windows are pinged: the ping/pong liveness contract is
// `xdg_wm_base`'s. An X11 window has no such ping, so it is left alone.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::shell::xdg::ShellClient;

use crate::state::ViewportState;
use viewport_ipc::Event;

/// How often to ping, and how long a pong may take before a window is called
/// unresponsive. A second between pings is gentle enough not to wake a desk
/// that is idle; five seconds is long enough that a busy client — a compile,
/// a load — is not mistaken for a dead one.
const PING_INTERVAL: Duration = Duration::from_secs(1);
const ANR_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Already flagged. The shell has a dialog up; pinging it again (or
    /// telling the shell again) would either nag the client or stack dialogs.
    Flagged,
}

/// The decision for one window in one ping round.
///
/// `now` and `timeout` are passed in rather than read here so the transitions
/// can be exercised without a `ViewportState` or a real clock. `saturating_`
/// guards the "ping sent in the future" case rather than panicking on it.
fn anr_step(flagged: bool, pending: Option<Instant>, now: Instant, timeout: Duration) -> AnrStep {
    if flagged {
        // A dialog is already up: no second ping, no second `view.anr`.
        return AnrStep::Flagged;
    }
    match pending {
        Some(sent) if now.saturating_duration_since(sent) >= timeout => AnrStep::Flag,
        Some(_) => AnrStep::Wait,
        None => AnrStep::Ping,
    }
}

/// Turn the policy off: forget every outstanding ping and hand back the
/// windows whose dialog has to come down.
///
/// Dropping the pending pings is what stops a window from being flagged the
/// instant the policy is switched back on: a ping sent before the switch was
/// never answered, but it is not evidence of silence *after* it.
fn anr_policy_off(pending: &mut HashMap<u32, Instant>, flagged: &mut HashSet<u32>) -> Vec<u32> {
    pending.clear();
    flagged.drain().collect()
}

/// A pong arrived for `id`: stop waiting on its ping, and report whether a
/// dialog was up — the caller resolves it exactly once.
fn anr_ack(pending: &mut HashMap<u32, Instant>, flagged: &mut HashSet<u32>, id: u32) -> bool {
    pending.remove(&id);
    flagged.remove(&id)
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

    /// One ping round: ping the windows not already waiting on a pong, and
    /// flag the ones whose pong is overdue.
    pub fn anr_tick(&mut self) {
        if !self.anr_enabled {
            // Draining on disable: flagged windows get their dialog taken
            // down, and pending pings do not survive to flag instantly on
            // re-enable.
            for id in anr_policy_off(&mut self.anr_pending, &mut self.anr_flagged) {
                self.notify(&Event::ViewAnrResolved { id });
            }
            return;
        }
        let now = Instant::now();
        // Collected first: pinging borrows the surface and flagging borrows
        // the state mutably, so the two cannot overlap.
        let candidates: Vec<u32> = self
            .views
            .iter()
            .filter(|v| v.mapped && v.visible && !v.minimized)
            .filter(|v| v.window.toplevel().is_some())
            .map(|v| v.id)
            .collect();

        for id in candidates {
            let step = anr_step(
                self.anr_flagged.contains(&id),
                self.anr_pending.get(&id).copied(),
                now,
                ANR_TIMEOUT,
            );
            match step {
                // Flagged: the dialog is up; waiting: the client is still
                // inside its grace period.
                AnrStep::Flagged | AnrStep::Wait => {}
                AnrStep::Flag => {
                    self.anr_pending.remove(&id);
                    self.anr_flagged.insert(id);
                    self.notify_anr(id);
                }
                AnrStep::Ping => {
                    let Some(view) = self.views.get(id) else {
                        continue;
                    };
                    let Some(toplevel) = view.window.toplevel() else {
                        continue;
                    };
                    let serial = SERIAL_COUNTER.next_serial();
                    // Only a ping that actually went out is waited on; a
                    // failed send must not become an overdue pong.
                    if toplevel.client().send_ping(serial).is_ok() {
                        self.anr_pending.insert(id, now);
                    }
                }
            }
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

    /// Tell the shell a window has stopped responding, so it can ask whether
    /// to wait or force quit.
    fn notify_anr(&mut self, id: u32) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        tracing::info!("view {id} is not responding to ping");
        self.notify(&Event::ViewAnr {
            id,
            app_id: view.app_id(),
            title: view.title(),
        });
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
        let mut flagged = HashSet::from([3, 4]);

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
    /// re-pinged and not re-announced every second — while a client that is
    /// merely slow is only ever waited on.
    #[test]
    fn an_overdue_pong_is_flagged_exactly_once() {
        let id = 7;
        let start = Instant::now();
        let mut pending = HashMap::new();
        let mut flagged = HashSet::new();

        // Round one: nothing outstanding, so the window is pinged.
        assert_eq!(
            anr_step(
                flagged.contains(&id),
                pending.get(&id).copied(),
                start,
                ANR_TIMEOUT
            ),
            AnrStep::Ping
        );
        pending.insert(id, start);

        // Inside the deadline it is a slow client, not a dead one.
        assert_eq!(
            anr_step(
                false,
                pending.get(&id).copied(),
                start + ANR_TIMEOUT / 2,
                ANR_TIMEOUT
            ),
            AnrStep::Wait
        );

        // Drive the round the way `anr_tick` does, a ping interval at a time,
        // for five times the deadline: exactly one flag, on the round the
        // deadline is reached, and never again.
        let mut flags = 0;
        let mut at = start;
        while at <= start + ANR_TIMEOUT * 5 {
            match anr_step(
                flagged.contains(&id),
                pending.get(&id).copied(),
                at,
                ANR_TIMEOUT,
            ) {
                AnrStep::Flag => {
                    flags += 1;
                    pending.remove(&id);
                    flagged.insert(id);
                }
                AnrStep::Ping => panic!("a flagged window must not be pinged again at {at:?}"),
                AnrStep::Wait | AnrStep::Flagged => {}
            }
            at += PING_INTERVAL;
        }
        assert_eq!(flags, 1, "one dialog, not one per ping round");
        assert!(flagged.contains(&id));
        assert!(
            !pending.contains_key(&id),
            "a flagged window is no longer waiting on its pong"
        );
    }

    /// The pong of a flagged window takes its dialog down once. A second pong
    /// (or one for a window that was never flagged) must not resolve again —
    /// the shell would hide a dialog that is no longer there.
    #[test]
    fn a_matching_pong_resolves_the_dialog_once() {
        let id = 7;
        let mut pending = HashMap::from([(id, Instant::now())]);
        let mut flagged = HashSet::from([id]);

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
                false,
                pending.get(&id).copied(),
                Instant::now(),
                ANR_TIMEOUT
            ),
            AnrStep::Ping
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
        let mut flagged = HashSet::new();

        // This is the transition the clearing below has to prevent: across the
        // disable window, the stale ping reads as overdue.
        assert_eq!(
            anr_step(false, pending.get(&id).copied(), later, ANR_TIMEOUT),
            AnrStep::Flag
        );

        assert!(anr_policy_off(&mut pending, &mut flagged).is_empty());
        assert!(pending.is_empty(), "the policy must forget the stale ping");

        // Re-enabled long after: ping afresh instead of accusing a window
        // that was never asked while the policy was off.
        assert_eq!(
            anr_step(false, pending.get(&id).copied(), later, ANR_TIMEOUT),
            AnrStep::Ping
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
        let end = rest.find("pub fn anr_pong(").expect("the end of anr_tick");
        let body = &rest[..end];

        assert!(
            body.contains("anr_step("),
            "the ping round must decide through `anr_step`"
        );
        assert!(
            body.contains("anr_policy_off("),
            "the disabled round must clear through `anr_policy_off`"
        );
        assert!(
            !body.contains("duration_since("),
            "the deadline comparison belongs to `anr_step`"
        );
    }
}
