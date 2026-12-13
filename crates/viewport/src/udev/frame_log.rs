// SPDX-License-Identifier: GPL-3.0-or-later
//
// Frame-pacing telemetry counters enabled by `VIEWPORT_FRAME_LOG`.

/// Why a client on a 240Hz screen gets 204 frames a second.
///
/// Counting rather than reasoning, because reasoning has already been wrong
/// once here: moving frame callbacks onto the vblank was supposed to fix the
/// shortfall and changed it by 0.3%.
///
/// The question these answer is which of two stories is true. Either the
/// vblanks arrive at the refresh rate and something drops frames between
/// them — `vblanks` will read ~240 and `flips` less — or the chain of
/// flip-vblank-flip is itself stalling, in which case `vblanks` reads ~204
/// too, and `empty` and `restarts` say what broke it. DRM only sends a vblank
/// event for a flip that was submitted, so a frame with nothing to draw ends
/// the chain until something restarts it, and the only thing that restarts it
/// is the frame clock — whose period is the refresh interval plus however
/// long its own tick took.
///
/// Off unless asked for. The counters themselves are a handful of increments,
/// but the summary is a log line a second, and a benchmark should not measure
/// a compositor that is writing about itself.
#[derive(Debug, Default)]
pub struct FrameLog {
    /// Vblank events that arrived.
    pub vblanks: u32,
    /// Flips queued. One per vblank is a chain that is keeping up.
    pub flips: u32,
    /// Render passes that reached the renderer and found nothing changed.
    /// Each one ends the chain: no flip, so no vblank to drive the next.
    pub empty: u32,
    /// Empty passes that ran with a client commit applied since the last flip.
    ///
    /// The half of `empty` that is not a still desk. An empty pass withholds
    /// the one signal a client pacing on presentation feedback waits for: no
    /// flip means no vblank, so no `presented`.
    ///
    /// Per device rather than per output, so on a multi-screen desk a commit
    /// on one screen counts against an empty pass on the other. Read with that
    /// in mind.
    pub empty_after_commit: u32,
    /// How long a client commit waits before the flip carrying it is queued,
    /// summed, and the worst single wait.
    ///
    /// The queueing delay, not the drawing cost — `render_nanos` already says
    /// the drawing is under a percent of a core. Note what it cannot see: a
    /// commit held by a fifo or commit-timing blocker has not reached the
    /// commit handler yet, so the wait starts when the blocker clears.
    pub commit_to_flip_nanos: u64,
    pub commit_to_flip_count: u32,
    pub commit_to_flip_worst: std::time::Duration,
    /// Render attempts that returned before building a frame because one was
    /// already in the air. Expected to be large — it is every commit a client
    /// makes between two frames — and cheap.
    pub skipped_pending: u32,
    /// Render attempts that returned because the output was off.
    pub skipped_off: u32,
    /// Renders driven by the frame clock rather than by a vblank. This is the
    /// chain being restarted, and the drift enters here.
    pub restarts: u32,
    /// Client surface commits. Equal to the client's frame rate by
    /// definition — one commit per frame it finishes — and here as the thing
    /// the two counters below are read against.
    pub commits: u32,
    /// Windows that had a frame callback queued when an invitation went out.
    ///
    /// This is the discriminator, and it is the number I should have gone
    /// looking for three theories ago. A client asks for a callback when it
    /// commits, and paints when it arrives. So at each frame:
    ///
    ///   `wanted` ≈ vblanks  — the client is asking every frame and being
    ///                         answered; if it still only paints 5 times in 6
    ///                         the invitation path is innocent and what is
    ///                         holding it up is on the buffer side, most
    ///                         likely waiting on one the compositor has not
    ///                         released.
    ///   `wanted` ≈ commits  — the client is *not* asking at some frames,
    ///                         because it has not committed yet, and the
    ///                         question moves to what it is blocked on.
    ///
    /// Either way this stops the guessing: every counter above measures the
    /// compositor's own frames, and all of them have read perfect while the
    /// client sat at five sixths of the refresh rate.
    pub wanted: u32,
    /// Fifo barriers signalled. This is the invitation for a client pacing
    /// itself with `wp_fifo_v1`, which is every client painting through Mesa —
    /// vkcube among them, which asks for no frame callbacks at all.
    ///
    /// Read against `flips`: a barrier per flip is a client being let go once
    /// per frame shown, which is the whole of what fifo promises.
    pub barriers: u32,
    /// Turns of the barrier tick — the timer that releases barriers when no
    /// vblank is coming. Like the frame clock it is armed after its own work,
    /// so it runs slower than the screen; unlike the frame clock it has never
    /// been measured. If barriers are being released from here rather than
    /// from the vblank while a client is painting, that is the same drift in
    /// a second place.
    pub barrier_ticks: u32,
    /// Turns of the barrier tick that did nothing because every screen had
    /// just flipped, and so left the job to those vblanks.
    pub barrier_ticks_deferred: u32,
    /// Turns that deferred while some screen had *not* flipped on its own.
    ///
    /// The multi-screen bug in one number, kept as a regression check. The
    /// deferral used to be one question for the device — "has anything flipped
    /// recently" — while the release it defers to walks a single screen's
    /// windows, so a monitor animating at the refresh rate silenced the tick
    /// for a second screen it never visited. Measured on a two-screen desk
    /// before the fix: 238 turns a second, every one deferred, every one of
    /// those on behalf of a screen that had not flipped.
    ///
    /// Now that the gate is asked per screen this should stay at zero. If it
    /// climbs, the gate has gone back to speaking for screens it does not
    /// visit.
    pub barrier_ticks_starved: u32,
    /// Turns of the event loop, and where the two things done at the end of
    /// each one go.
    ///
    /// calloop's own dispatch is not measurable from inside the callback, so
    /// what these bound is everything else: whatever is left after the commit
    /// handler, the drawing and the flush is calloop waking up and
    /// wayland-server parsing what arrived.
    pub loop_turns: u32,
    pub render_nanos: u64,
    pub flush_nanos: u64,
    /// Every client request, parsed and handed to a handler. The commit
    /// handler is inside this; so is everything vkcube sends around it —
    /// attach, damage, the fifo barrier, the commit-timing deadline.
    pub protocol_nanos: u64,
    pub protocol_dispatches: u32,
    /// Client requests actually parsed and handed to a handler.
    /// `dispatch_clients` counts them, which turns a percentage of a core into
    /// a price per request — the number that says whether the cost is the
    /// protocol implementation or what this compositor does inside it.
    pub protocol_messages: u64,
    /// CPU spent inside `EventLoop::dispatch` — everything calloop does per
    /// turn, including the client-request dispatch counted above.
    ///
    /// Thread CPU time, not wall clock, so blocking in `epoll_wait` is not in
    /// it. Subtract `protocol_nanos` and what is left is calloop's own work:
    /// the poll, deciding which sources are ready, and calling them.
    pub dispatch_cpu_nanos: u64,
    /// Thread CPU at the end of the last turn's callback, to difference
    /// against.
    pub cpu_at_turn: u64,
    /// Voluntary context switches at the last report: how many times this
    /// process actually blocked. Read against `loop_turns` it says whether a
    /// turn is a real wakeup or a spin — the loop going round again without
    /// ever sleeping, which is a different bug with a different fix.
    pub blocked_at: u64,
    /// The shell waking the compositor to collect a frame or a message.
    pub shell_pings: u32,
    /// Nanoseconds spent inside the surface commit handler.
    ///
    /// A client in IMMEDIATE mode commits as fast as buffers come back —
    /// thirteen thousand times a second — and costs this compositor 58
    /// microseconds of CPU per commit against sway's 15, for the same client
    /// throughput. Measuring the handler separates "the work done per commit
    /// is expensive" from "being woken thirteen thousand times a second is
    /// expensive", which are different bugs with different fixes and are
    /// indistinguishable from the outside.
    pub commit_nanos: u64,
    /// Vblanks that found no barrier to release.
    ///
    /// Ten a second on a sixty hertz screen, and they are the missing frames.
    /// What this cannot say on its own is why: either the client had not
    /// committed yet, or it had and something released the barrier before this
    /// vblank could — which is what `barriers_at_tick` is for.
    pub vblanks_without_barrier: u32,
    /// Barriers released by the tick rather than by a vblank.
    ///
    /// The tick exists for a desk where nothing is being submitted, so under a
    /// client painting flat out this should be nearly zero. If it is not, the
    /// two are racing for the same job and the drifting one is winning some of
    /// the time — which would put the client's rate on the tick's period
    /// rather than the screen's, and the tick is armed after its own work.
    pub barriers_at_tick: u32,
    /// The longest gap between consecutive vblanks in this window.
    pub worst_gap: std::time::Duration,
    /// Gaps longer than one and a half refresh periods: a frame period that
    /// went by with nothing on it.
    pub stalls: u32,
    /// When this window started, and when the last vblank was.
    pub since: Option<std::time::Instant>,
    pub last_vblank: Option<std::time::Instant>,
}

/// This thread's CPU time in nanoseconds.
pub fn thread_cpu_nanos() -> u64 {
    let now = smithay::reexports::rustix::time::clock_gettime(
        smithay::reexports::rustix::time::ClockId::ThreadCPUTime,
    );
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

/// How many times this process has blocked, from the kernel's own count.
fn blocked_count() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0)
}

impl FrameLog {
    /// Enabled by `VIEWPORT_FRAME_LOG`, which is read once.
    pub fn from_env() -> Option<Self> {
        std::env::var_os("VIEWPORT_FRAME_LOG").map(|_| Self::default())
    }

    /// Report if a second has passed, on the wall clock.
    pub(super) fn report_if_due(&mut self, refresh: std::time::Duration) {
        self.report_at(std::time::Instant::now(), refresh);
    }

    /// One line a second, then start again. Reports whether one went out.
    ///
    /// Rates rather than totals: "204 vblanks, 204 flips" against a 240Hz
    /// screen is the whole answer, and it is only legible per second.
    ///
    /// `now` is a parameter rather than `Instant::now()` inside so the window
    /// boundary — and what a roll carries over — can be tested without waiting
    /// a second. All four of them are reference points rather than totals:
    /// `last_vblank` is differenced against to find the gap between two
    /// flips, which is what `worst_gap` and `stalls` are read from — a roll
    /// that dropped it would report the whole window's first gap as if it
    /// began at the process start. (Whether the *clock* may invite is decided
    /// from `Udev::last_vblank_of`, which is not telemetry and is not touched
    /// by this roll.) `blocked_at` and `cpu_at_turn` are differenced against
    /// too, so dropping them would print a spike of every block and every CPU
    /// nanosecond since the process started.
    fn report_at(&mut self, now: std::time::Instant, refresh: std::time::Duration) -> bool {
        let since = *self.since.get_or_insert(now);
        let elapsed = now.duration_since(since);
        if elapsed < std::time::Duration::from_secs(1) {
            return false;
        }
        let per_second = |count: u32| f64::from(count) / elapsed.as_secs_f64();
        let expected = if refresh.is_zero() {
            0.0
        } else {
            1.0 / refresh.as_secs_f64()
        };
        tracing::info!(
            "frames: {:.1} vblanks/s of {:.1} possible, {:.1} flips/s, {:.1} client commits/s, \
             {:.1} windows waiting on a callback/s, {:.1} fifo barriers released/s \
             ({:.1} of them by the tick), {:.1} vblanks with no barrier/s, \
             {:.1} barrier ticks/s ({:.1} deferred to a vblank, {:.1} starved), \
             {:.1} empty/s ({:.1} after a commit), \
             commit to flip {:.2}ms each over {:.0}/s (worst {:.2}ms), \
             {} stalls (worst gap {:.2}ms), {:.1} clock restarts/s, \
             {:.0} skipped for a flip in the air, {:.0} skipped for an output that is off, \
             commit handler {:.1}us each and {:.0}% of a core, \
             {:.0} loop turns/s ({:.1} per commit), render {:.0}% of a core, flush {:.0}%, \
             calloop dispatch {:.0}% of a core ({:.2}us a turn, of which {:.2}us is calloop\'s own), \
             protocol {:.0}% of a core over {:.0} dispatches/s \
             ({:.0} requests/s, {:.1} per dispatch, {:.2}us each), {:.0} blocks/s, \
             {:.0} shell pings/s",
            per_second(self.vblanks),
            expected,
            per_second(self.flips),
            per_second(self.commits),
            per_second(self.wanted),
            per_second(self.barriers),
            per_second(self.barriers_at_tick),
            per_second(self.vblanks_without_barrier),
            per_second(self.barrier_ticks),
            per_second(self.barrier_ticks_deferred),
            per_second(self.barrier_ticks_starved),
            per_second(self.empty),
            per_second(self.empty_after_commit),
            if self.commit_to_flip_count > 0 {
                self.commit_to_flip_nanos as f64 / f64::from(self.commit_to_flip_count) / 1e6
            } else {
                0.0
            },
            per_second(self.commit_to_flip_count),
            self.commit_to_flip_worst.as_secs_f64() * 1000.0,
            self.stalls,
            self.worst_gap.as_secs_f64() * 1000.0,
            per_second(self.restarts),
            per_second(self.skipped_pending),
            per_second(self.skipped_off),
            if self.commits > 0 {
                self.commit_nanos as f64 / f64::from(self.commits) / 1_000.0
            } else {
                0.0
            },
            self.commit_nanos as f64 / elapsed.as_secs_f64() / 10_000_000.0,
            per_second(self.loop_turns),
            if self.commits > 0 {
                f64::from(self.loop_turns) / f64::from(self.commits)
            } else {
                0.0
            },
            self.render_nanos as f64 / elapsed.as_secs_f64() / 10_000_000.0,
            self.flush_nanos as f64 / elapsed.as_secs_f64() / 10_000_000.0,
            self.dispatch_cpu_nanos as f64 / elapsed.as_secs_f64() / 10_000_000.0,
            if self.loop_turns > 0 {
                self.dispatch_cpu_nanos as f64 / f64::from(self.loop_turns) / 1000.0
            } else {
                0.0
            },
            if self.loop_turns > 0 {
                self.dispatch_cpu_nanos.saturating_sub(self.protocol_nanos) as f64
                    / f64::from(self.loop_turns)
                    / 1000.0
            } else {
                0.0
            },
            self.protocol_nanos as f64 / elapsed.as_secs_f64() / 10_000_000.0,
            per_second(self.protocol_dispatches),
            self.protocol_messages as f64 / elapsed.as_secs_f64(),
            if self.protocol_dispatches > 0 {
                self.protocol_messages as f64 / f64::from(self.protocol_dispatches)
            } else {
                0.0
            },
            if self.protocol_messages > 0 {
                self.protocol_nanos as f64 / self.protocol_messages as f64 / 1000.0
            } else {
                0.0
            },
            {
                let now = blocked_count();
                let delta = now.saturating_sub(self.blocked_at);
                self.blocked_at = now;
                delta as f64 / elapsed.as_secs_f64()
            },
            per_second(self.shell_pings),
        );
        let last = self.last_vblank;
        let blocked = self.blocked_at;
        let cpu = self.cpu_at_turn;
        *self = Self::default();
        self.since = Some(now);
        self.last_vblank = last;
        self.blocked_at = blocked;
        self.cpu_at_turn = cpu;
        true
    }
}

#[cfg(test)]
mod framing_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn refresh_60() -> Duration {
        Duration::from_nanos(1_000_000_000 / 60)
    }

    /// The counters a rate is read from accumulate inside a window and are
    /// only cleared when a report actually goes out.
    ///
    /// A report that zeroed them on every call would print "0.0 vblanks/s"
    /// once whatever drives it polled more often than the window, and one that
    /// cleared them after deciding *not* to print would drop a second's worth
    /// of events on the floor. Either way every later line is read against a
    /// window that does not cover the time it claims to.
    #[test]
    fn framing_counters_accumulate_until_the_window_closes() {
        let mut log = FrameLog::default();
        let t0 = Instant::now();
        assert!(
            !log.report_at(t0, refresh_60()),
            "the first call opens the window, it does not close one"
        );
        log.vblanks = 4;
        log.commits = 4;
        assert!(!log.report_at(t0 + Duration::from_millis(999), refresh_60()));
        assert_eq!(
            (log.vblanks, log.commits),
            (4, 4),
            "counters moved inside their own window"
        );
        assert!(
            log.report_at(t0 + Duration::from_secs(1), refresh_60()),
            "a second closes it"
        );
        assert_eq!(
            (log.vblanks, log.commits),
            (0, 0),
            "the next window starts empty"
        );
        assert_eq!(log.since, Some(t0 + Duration::from_secs(1)));
    }

    /// A roll keeps the four fields that are reference points rather than
    /// totals.
    ///
    /// `last_vblank` is differenced against to time the gap between two
    /// flips (`worst_gap`, `stalls`), so a report that reset it would report
    /// one enormous gap per second. Whether the fallback clock may invite is
    /// asked of `Udev::last_vblank_of` per screen, not of this field, which
    /// is why the clock's decision cannot be reset by a telemetry roll. The
    /// other three are differenced against (`blocked_at`, `cpu_at_turn`) or
    /// are the window's own start (`since`), and dropping them would print a
    /// spike of every block and every CPU nanosecond since the process
    /// started.
    #[test]
    fn framing_a_roll_keeps_the_reference_points() {
        let mut log = FrameLog::default();
        let t0 = Instant::now();
        let vblank = t0 - Duration::from_millis(3);
        log.last_vblank = Some(vblank);
        log.blocked_at = 1234;
        log.cpu_at_turn = 5678;
        assert!(!log.report_at(t0, refresh_60()), "the window opens here");
        log.vblanks = 60;

        assert!(log.report_at(t0 + Duration::from_secs(1), refresh_60()));

        assert_eq!(log.since, Some(t0 + Duration::from_secs(1)));
        assert_eq!(
            log.last_vblank,
            Some(vblank),
            "the vblank reference went with the roll"
        );
        assert_eq!(
            log.blocked_at, 1234,
            "this is differenced against, not summed"
        );
        assert_eq!(log.cpu_at_turn, 5678, "this is differenced against too");
        assert_eq!(log.vblanks, 0, "a window's counters do not carry over");
    }

    /// A window that has just closed does not close again.
    ///
    /// The report is driven from the vblank path, which can run twice in one
    /// turn. The second call must find a window that has only just opened:
    /// printing again would be a second line about the same events, and it
    /// would clear the counts taken since the first.
    #[test]
    fn framing_a_closed_window_does_not_roll_again_immediately() {
        let mut log = FrameLog::default();
        let t0 = Instant::now();
        assert!(!log.report_at(t0, refresh_60()));
        assert!(log.report_at(t0 + Duration::from_secs(2), refresh_60()));

        log.vblanks = 3;
        assert!(!log.report_at(t0 + Duration::from_secs(2), refresh_60()));
        assert_eq!(log.vblanks, 3, "an early report cleared the new window");
    }
}
