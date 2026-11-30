// SPDX-License-Identifier: GPL-3.0-or-later
//
// One-shot deadline timers backed by timerfd (visible to GLib's epoll integration
// when the WPE shell backend drives the event loop) with a generation-guarded
// calloop timer fallback.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction};

/// One-shot timer wrapping a lazy `timerfd` source + optional `calloop::timer`
/// fallback, with a generation counter so re-arms and cancellations supersede
/// any earlier fallback callback.
pub struct DeadlineTimer<D: 'static> {
    what: &'static str,
    run: fn(&mut D),
    fd: Option<OwnedFd>,
    tried_timerfd: bool,
    generation: Arc<AtomicU64>,
}

impl<D: 'static> DeadlineTimer<D> {
    /// Define a one-shot timer that invokes `run` when armed deadlines expire.
    pub(crate) fn new(what: &'static str, run: fn(&mut D)) -> Self {
        Self {
            what,
            run,
            fd: None,
            tried_timerfd: false,
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Arm the underlying `timerfd` for `delay`, lazily registering it with
    /// `loop_handle` on first use. Returns `false` if `timerfd` is unavailable
    /// or could not be armed (without falling back to calloop's timer wheel).
    pub(crate) fn arm_timerfd_only(
        &mut self,
        loop_handle: &LoopHandle<'static, D>,
        delay: Duration,
    ) -> bool {
        self.generation.fetch_add(1, Ordering::Relaxed);
        if !self.tried_timerfd {
            self.tried_timerfd = true;
            self.fd = create_timerfd(self.what, self.run, loop_handle);
        }
        arm_timerfd(self.what, self.fd.as_ref(), delay)
    }

    /// Arm a one-shot deadline for `delay`, preferring `timerfd` and falling
    /// back to a generation-guarded calloop `Timer` source when `timerfd` is
    /// unavailable.
    pub(crate) fn arm(&mut self, loop_handle: &LoopHandle<'static, D>, delay: Duration) -> bool {
        if self.arm_timerfd_only(loop_handle, delay) {
            return true;
        }
        let expected = self.generation.load(Ordering::Relaxed);
        let generation = Arc::clone(&self.generation);
        let run = self.run;
        let timer = Timer::from_duration(delay);
        if let Err(e) = loop_handle.insert_source(timer, move |_, _, state: &mut D| {
            if generation.load(Ordering::Relaxed) == expected {
                run(state);
            }
            TimeoutAction::Drop
        }) {
            tracing::warn!("{}: {e}", self.what);
            return false;
        }
        true
    }

    /// Cancel any pending deadline (disarming the `timerfd` and invalidating any
    /// queued calloop fallback timer via the generation counter).
    #[allow(dead_code)]
    pub(crate) fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        if let Some(fd) = self.fd.as_ref() {
            let _ = set_timerfd_spec(fd, Duration::ZERO);
        }
    }
}

fn create_timerfd<D: 'static>(
    what: &'static str,
    run: fn(&mut D),
    loop_handle: &LoopHandle<'static, D>,
) -> Option<OwnedFd> {
    use smithay::reexports::rustix::time::{timerfd_create, TimerfdClockId, TimerfdFlags};

    let fd = match timerfd_create(
        TimerfdClockId::Monotonic,
        TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
    ) {
        Ok(fd) => fd,
        Err(e) => {
            tracing::warn!("{what}: no timerfd ({e}), falling back to a loop timer");
            return None;
        }
    };
    let watched = match fd.try_clone() {
        Ok(watched) => watched,
        Err(e) => {
            tracing::warn!("{what}: could not dup the timer ({e})");
            return None;
        }
    };

    if let Err(e) = loop_handle.insert_source(
        Generic::new(watched, Interest::READ, Mode::Level),
        move |_, fd, state: &mut D| {
            // Drained, or a level-triggered source reports the same expiry for
            // ever and the loop never sleeps again.
            let mut buf = [0u8; 8];
            let _ = smithay::reexports::rustix::io::read(&*fd, &mut buf[..]);
            run(state);
            Ok(PostAction::Continue)
        },
    ) {
        tracing::warn!("{what}: could not watch the timer ({e})");
        return None;
    }

    Some(fd)
}

fn arm_timerfd(what: &'static str, fd: Option<&OwnedFd>, delay: Duration) -> bool {
    let Some(fd) = fd else {
        return false;
    };
    // A zero `it_value` disarms timerfd; clamp an already-due delay to 1 ns so
    // it fires immediately instead of disarming.
    let delay = delay.max(Duration::from_nanos(1));
    match set_timerfd_spec(fd, delay) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("{what}: could not arm the timer: {e}");
            false
        }
    }
}

fn set_timerfd_spec(
    fd: &OwnedFd,
    value: Duration,
) -> Result<(), smithay::reexports::rustix::io::Errno> {
    use smithay::reexports::rustix::time::{
        timerfd_settime, Itimerspec, TimerfdTimerFlags, Timespec,
    };

    let spec = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: Timespec {
            tv_sec: value.as_secs() as _,
            tv_nsec: value.subsec_nanos() as _,
        },
    };
    timerfd_settime(fd, TimerfdTimerFlags::empty(), &spec).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::calloop::EventLoop;

    #[derive(Default)]
    struct TestState {
        hits: usize,
    }

    fn hit(state: &mut TestState) {
        state.hits += 1;
    }

    #[test]
    fn deadline_timer_arms_rearms_and_cancels() {
        let mut event_loop: EventLoop<'static, TestState> = EventLoop::try_new().unwrap();
        let handle = event_loop.handle();
        let mut state = TestState::default();
        let mut timer = DeadlineTimer::new("test", hit);

        // One-shot expiry fires once.
        assert!(timer.arm(&handle, Duration::from_millis(5)));
        for _ in 0..4 {
            event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut state)
                .unwrap();
            if state.hits > 0 {
                break;
            }
        }
        assert_eq!(state.hits, 1);

        // Re-arming before expiry replaces the pending deadline rather than firing twice.
        assert!(timer.arm(&handle, Duration::from_millis(2)));
        assert!(timer.arm(&handle, Duration::from_millis(12)));
        std::thread::sleep(Duration::from_millis(20));
        event_loop
            .dispatch(Some(Duration::from_millis(1)), &mut state)
            .unwrap();
        assert_eq!(state.hits, 2);

        // Cancelling prevents a pending deadline from firing.
        assert!(timer.arm(&handle, Duration::from_millis(5)));
        timer.cancel();
        std::thread::sleep(Duration::from_millis(15));
        event_loop
            .dispatch(Some(Duration::from_millis(1)), &mut state)
            .unwrap();
        assert_eq!(state.hits, 2);
    }
}
