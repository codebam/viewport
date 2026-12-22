// SPDX-License-Identifier: GPL-3.0-or-later
//
// Frame barriers, shell overlays, damage and frame intervals.

use super::*;

/// The client surfaces that still exist, for the walks over the shell's pages
/// and the wallpaper terminal.
///
/// The destroy handlers drop these as they die (`shell_toplevel_destroyed`,
/// `background_toplevel_destroyed`), but that is bookkeeping rather than the
/// direct check [`ViewportState::live_lock_surfaces`] makes — any path that
/// leaves a stale surface behind walks a destroyed `WlSurface` and panics in
/// Smithay exactly as a dead lock surface does. The per-frame and per-vblank
/// passes filter here instead of trusting the bookkeeping. See
/// `live_lock_walk_tests`, which holds every walk to it.
///
/// The backends' presentation-feedback, dmabuf-feedback and frame-callback
/// passes go through the same borrowed iterators,
/// [`ViewportState::live_shell_pages`] and [`ViewportState::live_wallpapers`],
/// for the same reason and with the same requirement;
/// `every_client_surface_walk_keeps_the_live_ones` names them. They are
/// borrowed rather than allocated: these are per-output, per-frame walks, and
/// collecting a `Vec<WlSurface>` cloned every handle on every presented frame.
impl ViewportState {
    /// The lock surfaces that still exist, for the per-frame and per-vblank
    /// walks.
    ///
    /// A locker that exits without unlocking leaves its `LockSurface`s in
    /// `lock_surfaces` until the housekeeping sweep, and their `WlSurface`s are
    /// already destroyed. Every walk over them has to keep only the live ones:
    /// `with_surfaces_surface_tree` and `send_frames_surface_tree` walk a
    /// destroyed object's state and panic in Smithay's `lock_user_data`
    /// unwrap. The renderer and the barrier walks filter on `alive`; the two
    /// backend walks go through here so there is one answer.
    pub fn live_lock_surfaces(
        &self,
    ) -> impl Iterator<Item = &smithay::wayland::session_lock::LockSurface> + '_ {
        self.lock_surfaces
            .values()
            .filter(|lock| smithay::utils::IsAlive::alive(lock.wl_surface()))
    }

    /// The shell's live pages, borrowed: the per-frame feedback, callback
    /// and barrier walks iterate these without allocating a `Vec<WlSurface>`
    /// or cloning every handle on each presented frame.
    pub(crate) fn live_shell_pages(&self) -> impl Iterator<Item = &WlSurface> + '_ {
        self.shell_clients
            .iter()
            .filter_map(|shell| shell.surface())
            .filter(|surface| smithay::utils::IsAlive::alive(*surface))
    }

    /// The wallpaper terminals that still exist, borrowed for the same
    /// per-frame walks.
    pub(crate) fn live_wallpapers(&self) -> impl Iterator<Item = &WlSurface> + '_ {
        self.background_terminals
            .iter()
            .filter_map(|background| background.surface())
            .filter(|surface| smithay::utils::IsAlive::alive(*surface))
    }

    /// Let go of everything a client is waiting on for this frame.
    ///
    /// Two protocols block a commit until the compositor says so: wp-fifo,
    /// where a client asks to be paced by the display, and wp-commit-timing,
    /// where it asks for a commit to land at a particular time. Both are the
    /// compositor's to release, and a client whose barrier is never signalled
    /// does not simply lose the feature — it never paints again.
    ///
    /// Called where the frame callbacks are sent, which is the moment the
    /// frame this surface is part of has been handed to the display.
    pub fn release_frame_barriers(&mut self, output: &Output, frame_target: std::time::Duration) {
        let _ = self.released_frame_barriers(output, frame_target);
    }

    /// The same, reporting whether anything was actually let go.
    ///
    /// The tick needs to know: a round that releases nothing is a round that
    /// did not need to happen, and enough of those in a row means the clock
    /// can stop.
    pub fn released_frame_barriers(
        &mut self,
        output: &Output,
        frame_target: std::time::Duration,
    ) -> bool {
        self.released_barriers(output, frame_target, false)
    }

    /// Let go of commit-timing deadlines that are already past, and nothing
    /// else.
    ///
    /// For a screen this round is otherwise skipping because its own vblank is
    /// doing the releasing. A fifo barrier there is that vblank's to take —
    /// taking it here is what paced clients off this timer instead of off the
    /// screen. A deadline that has *already passed* is different: it is not
    /// pacing anything, it is only holding a commit.
    ///
    /// It holds it because Smithay blocks every commit carrying a deadline
    /// whether or not the deadline has arrived — unlike its fifo hook, which
    /// skips a barrier that is already signalled. So a commit aimed at a
    /// moment that has been and gone waits for whatever runs next, and on a
    /// screen with no frame coming that is this and only this.
    pub fn release_overdue_timers(&mut self, output: &Output) -> bool {
        let at = self.start_time.elapsed();
        self.released_barriers(output, at, true)
    }

    fn released_barriers(
        &mut self,
        output: &Output,
        frame_target: std::time::Duration,
        overdue_only: bool,
    ) -> bool {
        use smithay::desktop::utils::with_surfaces_surface_tree;
        use smithay::utils::Time;
        use smithay::wayland::commit_timing::CommitTimerBarrierStateUserData;
        use smithay::wayland::fifo::FifoBarrierCachedState;

        // The clock the *client* set its deadline on, which is CLOCK_MONOTONIC
        // and not this compositor's uptime. `frame_target` is time since the
        // compositor started — smaller than the real clock by however long the
        // machine has been up — so using it means every deadline is in the
        // future for ever and every timed commit blocks until the client gives
        // up. That is a client frozen on its first frame, and it looks exactly
        // like the fifo barrier not being signalled.
        let _ = frame_target;
        let now = smithay::reexports::rustix::time::clock_gettime(
            smithay::reexports::rustix::time::ClockId::Monotonic,
        );
        // The deadline to compare against is the frame this round is about to
        // draw, which is the *next* refresh — not this instant.
        //
        // A commit-timing deadline says "do not show this before T". The frame
        // being built now is the one that will be presented at the next
        // vblank, so what belongs in it is everything due by then. Comparing
        // against the present moment instead holds a commit aimed at the next
        // vblank until that vblank has already happened, so it misses the
        // frame it was aimed at and goes in the one after.
        //
        // Mesa aims exactly there — one refresh ahead — on every frame, so
        // every frame was arriving a frame late, and any jitter in when this
        // round ran turned "late" into "a whole refresh late". That is the
        // client sitting at five sixths of the rate: with commit-timing off
        // and fifo left on, the same client goes from 204.1fps to 239.2 of a
        // possible 239.76.
        //
        // Except when only the overdue are wanted: then the moment is now, so
        // a deadline aimed at the frame after this one is left for the vblank
        // that will actually show it.
        //
        // This output's own period, not the fastest output's: the deadline
        // this round answers for is the next refresh *of this screen*, so on
        // a mixed desk a 60 Hz head's commit-timing target is a 60 Hz period
        // ahead, not the 240 Hz head's. The tick itself is still armed at
        // the fastest period (see `frame_interval`), which only means the
        // slow head is visited more often than it needs — the target it is
        // compared against is what paces the release.
        let refresh = if overdue_only {
            std::time::Duration::ZERO
        } else {
            self.frame_interval_of(output)
        };
        let target: Time<smithay::utils::Monotonic> =
            (std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32) + refresh).into();
        let released = std::cell::Cell::new(false);
        // Counted rather than just flagged: `released` answers "was this round
        // worth running", and what the pacing question needs is how many.
        let signalled = std::cell::Cell::new(0u32);
        let woken: std::cell::RefCell<Vec<smithay::reexports::wayland_server::Client>> =
            std::cell::RefCell::new(Vec::new());

        let release = |surface: &WlSurface, states: &smithay::wayland::compositor::SurfaceData| {
            let wake = |signalled: bool| {
                if !signalled {
                    return;
                }
                if let Some(client) = surface.client() {
                    let mut woken = woken.borrow_mut();
                    if !woken.iter().any(|c| c.id() == client.id()) {
                        woken.push(client);
                    }
                }
            };
            if let Some(mut timer) = states
                .data_map
                .get::<CommitTimerBarrierStateUserData>()
                // Read, not obeyed: this runs every barrier round, and a lock
                // poisoned once by some other thread's panic would pace no
                // client ever again.
                .map(|timer| timer.lock().unwrap_or_else(|e| e.into_inner()))
            {
                if timer.signal_until(target) {
                    tracing::trace!("commit-timing: a deadline reached");
                    released.set(true);
                    wake(true);
                }
            }
            // The current half, taken out. This is what `wayland::fifo`
            // documents and what anvil does, and both halves of that matter.
            //
            // Taken, because a barrier left in place is found again on the next
            // round, already signalled, and reported as nothing released —
            // which is what the quiet stretch measures, and enough of those
            // stop the clock under a client that is still waiting.
            //
            // Current only, because pending is where the pre-commit hook looks
            // for the barrier to hand the *next* commit, and it skips blocking
            // outright if what it finds is already signalled
            // (`wayland/fifo/mod.rs:257`). Signalling pending is therefore not
            // a belt-and-braces release: it is switching the pacing off. The
            // barrier a blocked commit is waiting on is not lost by leaving
            // pending alone — Smithay carries it in the transaction and puts it
            // in the current half when that commit applies, which is the round
            // this signals it in.
            // Left alone entirely when only the overdue are wanted: this
            // screen has a vblank coming, and that vblank is what a fifo
            // barrier means. Taking it here would pace the client off this
            // timer rather than off the screen, which is the drift measured at
            // five sixths of the refresh rate.
            let barrier = if overdue_only {
                None
            } else {
                states
                    .cached_state
                    .get::<FifoBarrierCachedState>()
                    .current()
                    .barrier
                    .take()
            };
            if let Some(barrier) = barrier {
                barrier.signal();
                tracing::trace!("fifo: a barrier released");
                released.set(true);
                signalled.set(signalled.get() + 1);
                wake(true);
            }
        };

        // Only the windows on this output. Walking every window once per
        // output did the same work twice on a two-monitor desktop and made a
        // release on one screen look like a reason to draw the other.
        for window in self.space.elements_for_output(output) {
            window.with_surfaces(&release);
        }
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.with_surfaces(&release);
        }
        // A locker that exited leaves its surfaces behind until the next
        // housekeeping tick, and a destroyed `WlSurface` has no user data to
        // walk — `with_surfaces_surface_tree` would panic on it. Only the
        // live lock surface for this output is released.
        if !self.lock_surfaces.is_empty() {
            let output_name = output.name();
            if let Some(lock) = self
                .lock_surfaces
                .get(&output_name)
                .filter(|lock| smithay::utils::IsAlive::alive(lock.wl_surface()))
            {
                with_surfaces_surface_tree(lock.wl_surface(), &release);
            }
        }
        for surface in self.live_shell_pages() {
            with_surfaces_surface_tree(surface, &release);
        }
        // And the wallpaper terminal, which is in none of the four collections
        // above and is as entitled to be paced as anything else that paints.
        //
        // Leaving it out is a client that paints its swapchain full and then
        // stops for ever. rio does exactly that: mesa's Vulkan WSI paces on
        // wp-fifo, three buffers went out in the first thirty milliseconds,
        // the fourth commit blocked on a barrier nothing here ever signalled,
        // and what was on screen was a terminal's first blank frame. It looked
        // precisely like the wallpaper not being drawn at all — which is what
        // it was reported as — and foot hid it, because foot paints into
        // shared memory and asks for no pacing.
        for surface in self.live_wallpapers() {
            with_surfaces_surface_tree(surface, &release);
        }
        // After the walks, so the closure's borrows are done with.
        let signalled = signalled.get();
        if signalled > 0 {
            if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
                log.barriers += signalled;
            }
        }
        // The part that makes any of it work. Signalling a barrier only sets a
        // flag; the commit it was blocking sits in a queue that nothing looks
        // at again until the compositor says a blocker cleared. Without this
        // the client commits for ever and the compositor applies none of them,
        // which from the outside is a window frozen on its first frame while
        // the client is busy and healthy.
        let woken = woken.into_inner();
        if !woken.is_empty() {
            let dh = self.display_handle.clone();
            for client in woken {
                if let Some(data) = client.get_data::<crate::state::ClientState>() {
                    data.compositor_state.blocker_cleared(self, &dh);
                }
            }
        }
        released.get()
    }

    /// Whether anything is waiting on a barrier, as far as can be told.
    ///
    /// A fifo barrier sits in the surface's current state from the commit that
    /// set it until the compositor takes it, so it can be seen directly. A
    /// commit timer cannot: Smithay keeps its deadlines private and offers no
    /// way to ask whether any are left. So a surface that has ever used one
    /// counts as waiting, and `arm_barrier_tick` stops re-arming after a
    /// stretch of wall time that releases nothing — the next commit starts
    /// the clock again, which is the only moment a new deadline can appear.
    pub fn barriers_outstanding(&self) -> bool {
        use smithay::wayland::commit_timing::CommitTimerBarrierStateUserData;
        use smithay::wayland::fifo::{FifoBarrierCachedState, FifoCachedState};

        // Once any surface has ever been seen holding this state, the answer
        // is yes without looking: the requests that set it are answered inside
        // Smithay, so this walk is the only thing that could notice one
        // arriving, and there is no moment where it leaving is visible either.
        // A monotonic flag rather than a count, for exactly that reason — the
        // cost is a tick that keeps running on a desktop whose fifo client is
        // long gone, against a walk over every window's tree on every commit,
        // which is what this exists to stop paying. See `barrier_ever_armed`.
        //
        // The exception is the end of a barrier tick's quiet stretch: the
        // tick is the one caller that already paid for a walk, so it clears
        // the flag there (see `release_barriers`) and the next call re-walks
        // exactly once. A surface exists that used the protocol but is not
        // waiting now still counts as waiting through that walk — the flag
        // is re-armed by any commit that re-asks, so the steady state after
        // every client leaves is one walk per quiet stretch, not per commit.
        if self.barrier_ever_armed.get() {
            return true;
        }

        let waiting = std::cell::Cell::new(false);
        {
            let mut look =
                |_surface: &WlSurface, states: &smithay::wayland::compositor::SurfaceData| {
                    if waiting.get() {
                        return;
                    }
                    // Not "is a barrier sitting here" — that misses the case
                    // this whole tick exists for. A commit blocked on a barrier
                    // has had that barrier taken out of the surface state by
                    // the pre-commit hook and handed to the blocker, so the
                    // surface looks empty at exactly the moment the client is
                    // stuck. What it does not hide is that the client asked
                    // for fifo at all, which is in `FifoCachedState`.
                    //
                    // So: a surface that uses either protocol keeps the clock
                    // running. A fifo client wants a frame every refresh
                    // anyway, and the frame is what carries the callback and
                    // the presentation feedback it is waiting on.
                    let mut fifo_request = states.cached_state.get::<FifoCachedState>();
                    let asks_for_fifo = {
                        let pending = *fifo_request.pending();
                        let current = *fifo_request.current();
                        pending.set_barrier
                            || pending.wait_barrier
                            || current.set_barrier
                            || current.wait_barrier
                    };
                    let mut fifo = states.cached_state.get::<FifoBarrierCachedState>();
                    if asks_for_fifo
                        || fifo.current().barrier.is_some()
                        || fifo.pending().barrier.is_some()
                        || states
                            .data_map
                            .get::<CommitTimerBarrierStateUserData>()
                            .is_some()
                    {
                        waiting.set(true);
                    }
                };
            for window in self.space.elements() {
                window.with_surfaces(&mut look);
                if waiting.get() {
                    break;
                }
            }
            // And the surfaces that are not in the space. A layer surface, the
            // shell's own client surfaces and a live lock screen can set a fifo
            // barrier or a commit-timing deadline too, and `released_barriers`
            // is what releases them — but only if the tick the detector arms
            // ever runs. A blocked commit makes no damage, so if this walk
            // misses the surface there is no frame and no vblank to lift it.
            if !waiting.get() {
                'outputs: for output in self.space.outputs() {
                    for layer in smithay::desktop::layer_map_for_output(output).layers() {
                        layer.with_surfaces(&mut look);
                        if waiting.get() {
                            break 'outputs;
                        }
                    }
                }
            }
            if !waiting.get() {
                for surface in self.live_shell_pages() {
                    smithay::desktop::utils::with_surfaces_surface_tree(surface, &mut look);
                    if waiting.get() {
                        break;
                    }
                }
            }
            if !waiting.get() {
                for lock in self.live_lock_surfaces() {
                    smithay::desktop::utils::with_surfaces_surface_tree(
                        lock.wl_surface(),
                        &mut look,
                    );
                    if waiting.get() {
                        break;
                    }
                }
            }
            // And the wallpaper terminal, which is not in the space.
            //
            // Without it the clock stops under a blocked wallpaper: nothing
            // else on an otherwise empty desktop is waiting, so the tick
            // decides there is nothing to keep running for and the one client
            // that needed the next round never gets it.
            if !waiting.get() {
                for surface in self.live_wallpapers() {
                    smithay::desktop::utils::with_surfaces_surface_tree(surface, &mut look);
                    if waiting.get() {
                        break;
                    }
                }
            }
        }
        let waiting = waiting.get();
        if waiting {
            self.barrier_ever_armed.set(true);
        }
        waiting
    }

    /// Whether any surface has ever been seen asking for a fifo barrier or a
    /// commit-timing deadline.
    ///
    /// Set on the committing surface by [`Self::note_barrier_request`] (and
    /// by the full walk in [`Self::barriers_outstanding`]), cleared only at
    /// the end of a barrier tick's quiet stretch. A desk where no client has
    /// ever used either protocol answers false, and the per-vblank release
    /// walk and the per-commit arming are both skipped — the walk over every
    /// surface tree is the cost this flag exists to avoid.
    pub fn barrier_activity(&self) -> bool {
        self.barrier_ever_armed.get()
    }

    /// Notice a fifo or commit-timing request on the committing surface
    /// itself.
    ///
    /// Both protocols answer inside Smithay through their own pre-commit
    /// hooks, so there is no compositor callback when a client sets a
    /// barrier or a deadline. What there is, for every surface from creation,
    /// is the compositor's own pre-commit hook (`new_surface` installs it
    /// before the protocol hooks and before a commit can block), and looking
    /// at the committing surface's state there is O(1) against walking every
    /// window, layer, shell page, lock screen and wallpaper on the desk.
    ///
    /// A surface that uses commit-timing keeps its barrier state in
    /// `data_map`; a fifo request sits in `FifoCachedState`'s pending or
    /// current half, or as a cached barrier, and `CommitTimerStateUserData`'s
    /// pending timestamp covers the first commit of a timer — the one whose
    /// hook has not run yet when ours does, and the one that can block.
    pub fn note_barrier_request(&self, surface: &WlSurface) {
        use smithay::wayland::commit_timing::{
            CommitTimerBarrierStateUserData, CommitTimerStateUserData,
        };
        use smithay::wayland::fifo::{FifoBarrierCachedState, FifoCachedState};

        if self.barrier_ever_armed.get() {
            return;
        }
        let asks = smithay::wayland::compositor::with_states(surface, |states| {
            let mut fifo_request = states.cached_state.get::<FifoCachedState>();
            let pending = *fifo_request.pending();
            let current = *fifo_request.current();
            let mut fifo = states.cached_state.get::<FifoBarrierCachedState>();
            pending.set_barrier
                || pending.wait_barrier
                || current.set_barrier
                || current.wait_barrier
                || fifo.current().barrier.is_some()
                || fifo.pending().barrier.is_some()
                || states
                    .data_map
                    .get::<CommitTimerBarrierStateUserData>()
                    .is_some()
                || states
                    .data_map
                    .get::<CommitTimerStateUserData>()
                    .is_some_and(|state| state.borrow().timestamp.is_some())
        });
        if asks {
            self.barrier_ever_armed.set(true);
        }
    }

    /// Keep a clock running while a client is blocked on a barrier.
    ///
    /// This is the half that was missing when these two protocols were first
    /// advertised and then withdrawn. The compositor draws when there is
    /// damage; a blocked commit produces none, so the frame that would have
    /// released the barrier never happens and the client waits for a
    /// compositor that is waiting for the client. Six hundred lines of
    /// "nothing to draw" and a terminal frozen on its first frame.
    ///
    /// So while anything is outstanding, a timer runs at roughly the refresh
    /// interval, signals what is due, and asks for a frame. Once nothing is
    /// waiting the timer stops, and an idle desktop goes back to drawing
    /// nothing at all.
    pub fn arm_barrier_tick(&mut self) {
        if self.barrier_tick {
            return;
        }
        // Nothing can be outstanding until a commit has been seen asking:
        // `note_barrier_request` sets this flag on the committing surface,
        // and the quiet stretch's verification walk clears it when every
        // client has gone. Without it the full surface-tree walk below would
        // run on every commit and every vblank for a desk that never used
        // wp-fifo or wp-commit-timing.
        if !self.barrier_ever_armed.get() {
            return;
        }
        if !self.barriers_outstanding() {
            return;
        }
        let interval = self.frame_interval();

        // On a timerfd, for the same reason the frame clock is: this tick is
        // the *only* thing that can free a client blocked on a barrier when
        // nothing else is happening. A blocked commit makes no damage, so
        // there is no frame, so there is no vblank, so `on_vblank` — the other
        // half of the release — never runs either. Under the web engine GLib
        // owns the blocking poll and cannot see a calloop timer, so this tick
        // used to arrive only when a mouse or another window woke the loop for
        // unrelated reasons. That is a terminal on an empty workspace showing
        // nothing of what is typed into it: rio paints through Mesa, Mesa
        // paces itself with `wp_fifo_v1`, and every one of its commits waits
        // on a barrier this tick was supposed to lift.
        self.barrier_tick = self.barrier_timer.arm(&self.loop_handle, interval);
    }

    /// One turn of the barrier tick: let go of whatever is due.
    pub(super) fn release_barriers(&mut self) {
        self.barrier_tick = false;
        if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
            log.barrier_ticks += 1;
        }

        // Not while the vblank is doing it.
        //
        // A fifo barrier says "the frame this commit made has been shown", so
        // the moment to signal it is the vblank that showed it. This tick is
        // for a desk where no frame is being submitted and so no vblank is
        // coming — a client blocked on a barrier makes no damage, which makes
        // no frame, which makes no vblank to lift it.
        //
        // Left running alongside the vblank it does not add safety, it takes
        // the job over. It fires part way through the frame period and takes
        // the barrier before the frame it belongs to has been presented, so
        // the vblank arrives to an empty queue and does nothing — measured at
        // 60Hz: 50 barriers a second, every one of them released here and none
        // at the vblank, with ten vblanks a second finding nothing to do.
        //
        // The client is then paced by this timer rather than by the screen,
        // and this timer is armed after its own work, so it is always slower.
        // That is the whole of a client sitting at five sixths of the refresh
        // rate at every rate tried — 50.4 of 60, 101.8 of 120, 203.4 of 240 —
        // while the compositor flipped on every single vblank at under 2% of
        // a core.
        //
        // Still re-armed below, so it takes over within two frames if the
        // chain really does stop — but only while the quiet stretch has not
        // elapsed, and past it only while a walk still finds a surface
        // asking. A vblank that is doing the work is not a reason to keep a
        // second clock running after the last barrier client has gone; see
        // `settle_barrier_tick`.
        //
        // Asked once per screen rather than once for the device. It used to be
        // one stamp — "has *anything* flipped lately" — and the release it
        // defers to is one screen's windows, so a second monitor animating at
        // the refresh rate kept that stamp fresh and silenced this tick for a
        // screen it never visited. Measured on a two-screen desk: 238 turns a
        // second, every one of them deferred, and every one of those deferrals
        // made on behalf of a screen that had not flipped.
        //
        // What waits behind it is worse than a late fifo barrier. Smithay
        // blocks *every* commit carrying a commit-timing deadline, including
        // one already in the past — unlike its fifo hook, which skips a
        // barrier that is already signalled — so this pass is the only thing
        // that lets such a commit through. Deferring it on another screen's
        // behalf is how a terminal ends up at seven frames a second on a 240Hz
        // display with the compositor idle.
        let at = self.start_time.elapsed();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let mut released = false;
        let mut walked = 0usize;
        for output in &outputs {
            // This screen's own last flip, not the newest anywhere. A screen
            // whose vblank is doing the releasing does not need this pass.
            // "Recently" is measured in this screen's own periods: on a
            // mixed desk the fastest interval would call a 60 Hz head quiet
            // twice a period early and take over its vblank's release.
            let own_interval = self.frame_interval_of(output);
            let own_vblank = self.udev.as_ref().is_some_and(|udev| {
                udev.last_vblank_of(output)
                    .is_some_and(|at| at.elapsed() < own_interval * 2)
            });
            if own_vblank {
                // Its vblank has the fifo barriers. What that vblank will not
                // do is let go of a deadline that has already passed, because
                // it only signals up to the frame it is about to show — and a
                // commit held on a stale deadline is not waiting for a frame,
                // it is just waiting.
                if self.release_overdue_timers(output) {
                    released = true;
                    self.mark_output_dirty(output);
                }
                continue;
            }
            walked += 1;
            // Counted before the call, so what it adds to `barriers` can be
            // told apart afterwards: this is the tick's share of the releases,
            // and under a client painting flat out it should be nearly none.
            let before = self
                .udev
                .as_ref()
                .and_then(|udev| udev.frame_log.as_ref())
                .map(|log| log.barriers);
            if self.released_frame_barriers(output, at) {
                released = true;
                self.mark_output_dirty(output);
            }
            if let Some(before) = before {
                if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
                    log.barriers_at_tick += log.barriers.saturating_sub(before);
                }
            }
        }
        // Every screen was flipping on its own, so this turn had nothing to
        // do. The same early exit as before, reached per-screen rather than
        // for the device — and `starved` should now stay at zero, because a
        // screen that has not flipped is one this walked.
        if walked == 0 {
            let starved = self.udev.as_ref().is_some_and(|udev| {
                self.space.outputs().any(|output| {
                    udev.last_vblank_of(output)
                        .is_none_or(|at| at.elapsed() >= self.frame_interval_of(output) * 2)
                })
            });
            if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
                log.barrier_ticks_deferred += 1;
                if starved {
                    log.barrier_ticks_starved += 1;
                }
            }
            // Deferred is not the same as exempt. This round released nothing
            // of its own, but it is still a round of the clock, and the quiet
            // stretch is what stops the clock. Returning from here armed the
            // timer for ever: with no outputs at all every round lands in this
            // branch, and so does every round on a desk whose screens are all
            // flipping — including after the last fifo client has exited, when
            // nothing is outstanding and the wakeups buy nothing. See
            // `settle_barrier_tick`.
            self.settle_barrier_tick(released);
            return;
        }
        self.settle_barrier_tick(released);
    }

    /// Stamp the quiet stretch and decide whether the barrier clock runs on.
    ///
    /// Both endings of [`Self::release_barriers`] land here — the round that
    /// walked a screen, and the round that deferred to every screen's own
    /// vblank. The second used to re-arm straight from its early exit and so
    /// never reached the stop condition at all: a desk with no outputs (every
    /// round `walked == 0`) or one whose screens are all flipping woke the
    /// loop at the refresh rate for the life of the session, releasing
    /// nothing, and — because the empty stretch below is also where the
    /// monotonic flag is given back — never letting `barrier_ever_armed` go
    /// either.
    ///
    /// Nothing is stranded by stopping from the deferred branch as well,
    /// because the clock only stops when a full walk finds no surface asking:
    /// a blocked fifo commit, or any surface that has ever used commit
    /// timing, keeps `barriers_outstanding` answering yes, and a screen that
    /// later stops flipping is then simply walked by the round that follows.
    fn settle_barrier_tick(&mut self, released: bool) {
        // Only when something was let go. Releasing a barrier applies the
        // commit it was blocking, and an applied commit is damage, and damage
        // is what asks for a frame — so the frame arrives without being
        // demanded here. Asking anyway drew every output at the refresh rate
        // for as long as one client used the protocol, which on a second
        // monitor with nothing on it is pure heat.
        //
        // The quiet stretch is elapsed wall time, not a tick count: the tick
        // is armed at the fastest output's period, so sixty ticks is a
        // second at 60 Hz and a quarter of one at 240 Hz. Stamping the last
        // release (and the first empty round, for a clock armed with nothing
        // ever released) keeps the stretch a second at every rate.
        if released || self.barrier_quiet_since.is_none() {
            self.barrier_quiet_since = Some(std::time::Instant::now());
        }
        let quiet_done = self
            .barrier_quiet_since
            .is_some_and(|since| since.elapsed() >= Self::QUIET);
        // A tick that has released nothing for a second is a tick nobody
        // needs: the deadlines that could not be seen have all passed, or
        // there were none. A commit is the only thing that can make a new one,
        // and a commit arms this again.
        //
        // Unless something is still waiting. `QUIET` is a backstop for
        // commit-timing, whose deadlines Smithay keeps private so an empty
        // round cannot be told from a finished one — but fifo *can* be seen,
        // and a fifo client's blocked commit never reaches `commit()` to arm
        // this again. Letting the stretch stop the clock under one is how a
        // terminal ends up waiting on a compositor that has stopped looking.
        //
        // The quiet stretch is also where the monotonic flag is given up.
        // `barrier_ever_armed` makes `barriers_outstanding` answer yes
        // without walking, so on its own the clock would re-arm forever
        // after the last fifo client exits — every round releasing nothing,
        // the quiet stretch elapsing, and the second clause above still true.
        // Clearing the flag here costs one walk per quiet stretch, and that
        // walk is the one the check below already runs: if it finds a
        // surface still asking, it re-arms the flag and the clock keeps
        // pace as before; if it finds none — every client gone, or none
        // asking any more — the clock stops and the next commit re-arms
        // it by walking again. A client between commits whose state still
        // asks is found by that walk, so nothing still waiting is stranded.
        //
        // Finding one starts the stretch over rather than leaving it elapsed.
        // This is the round that paid for the walk, and leaving the stamp
        // where it is would clear the flag and walk again on every round
        // from here on: a desk whose screens are doing the releasing (so this
        // tick's own `released` is never set) would pay the whole
        // surface-tree walk once per refresh for as long as one fifo client
        // kept its state, which is most of what the flag exists to avoid.
        // One walk a second answers the same question.
        if !quiet_done {
            self.arm_barrier_tick();
        } else {
            self.barrier_ever_armed.set(false);
            if self.barriers_outstanding() {
                self.barrier_quiet_since = Some(std::time::Instant::now());
                self.arm_barrier_tick();
            }
        }
    }

    /// Replace the list of shell rectangles that float above the windows.
    ///
    /// Ids are kept by position and only minted when the list grows, because a
    /// render element with a new id every frame tells the damage tracker that
    /// everything changed. When the list shrinks the ids beyond it go too:
    /// kept, they would grow by whatever the largest list ever sent was, for
    /// the life of the session.
    ///
    /// `hits` is the subset of them that takes the pointer. Everything the
    /// shell floats does, bar one: see `shell_overlay_hits`. And `keep_focus`
    /// is the subset of those whose press must leave the keyboard's focus
    /// alone: see `shell_overlay_keep_focus`.
    pub fn set_shell_overlays(
        &mut self,
        rects: Vec<smithay::utils::Rectangle<i32, Logical>>,
        hits: Vec<smithay::utils::Rectangle<i32, Logical>>,
        blur: Vec<smithay::utils::Rectangle<i32, Logical>>,
        keep_focus: Vec<smithay::utils::Rectangle<i32, Logical>>,
    ) {
        // A cap rather than trust: the list comes over the control socket, and
        // the render elements it becomes are walked on every frame. A client
        // that sends millions is refused here rather than allowed to grow the
        // element list until the desktop cannot draw.
        if rects.len() > MAX_SHELL_OVERLAYS {
            tracing::warn!(
                "shell.overlay sent {} rectangles; more than the {} allowed, refused",
                rects.len(),
                MAX_SHELL_OVERLAYS
            );
            self.notify(&Event::Error {
                context: "shell.overlay".to_owned(),
                message: format!(
                    "{} rectangles is more than the {} this compositor takes",
                    rects.len(),
                    MAX_SHELL_OVERLAYS
                ),
            });
            return;
        }
        if !self.shell_overlays.update(rects, hits, blur, keep_focus) {
            return;
        }
        // What is under the pointer just changed without the pointer moving,
        // and the pointer's focus is only worked out when it moves.
        let _ = self.refresh_pointer_focus();
        // The stack changed without anything committing, and a desktop nobody
        // is touching produces no damage of its own — so without this the
        // notification appears on the next frame something else happens to
        // cause, which on an idle desktop is none.
        self.needs_render = true;
    }

    /// Ask for a frame on whichever screens show this surface.
    ///
    /// A client painting at its own rate is the common case, and marking the
    /// whole desktop for it means the other monitor attempts a frame per
    /// commit and finds nothing — two thousand of them in five seconds, for a
    /// cube on the first screen. Falls back to everything when the surface is
    /// not a window this compositor has placed: a layer surface, a popup, the
    /// lock screen, or a window between mapping and being given a rectangle.
    pub fn mark_dirty_for_surface(&mut self, surface: &WlSurface) {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }
        let outputs = self
            .views
            .find_by_surface(&root)
            .map(|view| self.space.outputs_for_element(&view.window))
            .unwrap_or_default();
        if outputs.is_empty() {
            self.needs_render = true;
            return;
        }
        for output in outputs {
            self.mark_output_dirty(&output);
        }
    }

    /// Ask for a frame on one output rather than all of them.
    ///
    /// A pacing barrier belongs to a window, a window is on a screen, and the
    /// other screen has no reason to be redrawn for it. Falls back to marking
    /// everything if the output has no CRTC here, which is the nested backend
    /// and the moment between a monitor arriving and being brought up.
    pub fn mark_output_dirty(&mut self, output: &Output) {
        self.arm_frame_clock();
        let crtc = self.udev.as_ref().and_then(|udev| {
            udev.outputs()
                .find(|(_, surface)| &surface.output == output)
                .map(|(id, _)| id)
        });
        match crtc {
            Some(crtc) => {
                self.dirty_outputs.insert(crtc);
            }
            None => self.needs_render = true,
        }
        // A mirror sink is not in `Space`, so `outputs_for_element` cannot
        // discover it. It still needs every frame its source receives.
        if !self.output_mirrors.is_empty() {
            let name = output.name();
            let sinks: Vec<Output> = self
                .output_mirrors
                .iter()
                .filter(|(_, source)| source.as_str() == name)
                .filter_map(|(sink, _)| self.any_output_by_name(sink))
                .collect();
            for sink in sinks {
                if let Some(id) = self.udev.as_ref().and_then(|udev| {
                    udev.outputs()
                        .find(|(_, surface)| surface.output == sink)
                        .map(|(id, _)| id)
                }) {
                    self.dirty_outputs.insert(id);
                }
            }
        }
    }

    /// How long one frame lasts on the fastest output, near enough.
    ///
    /// Near enough because this paces a fallback clock rather than the display
    /// itself: a barrier released a millisecond late is a frame late at worst,
    /// and the alternative is no frame ever.
    pub fn frame_interval(&self) -> std::time::Duration {
        self.space
            .outputs()
            .filter_map(|output| output.current_mode())
            .map(|mode| mode.refresh.max(1) as u64)
            .max()
            .map(|refresh| std::time::Duration::from_nanos(1_000_000_000_000 / refresh))
            .unwrap_or_else(|| std::time::Duration::from_millis(16))
    }
}

/// One shell overlay rectangle paired with its stable element and optional blur ids.
pub struct OverlaySlot {
    pub rect: smithay::utils::Rectangle<i32, Logical>,
    pub id: smithay::backend::renderer::element::Id,
    pub blur_id: Option<smithay::backend::renderer::element::Id>,
}

/// Shell rectangles lifted above windows (`shell.overlay`), keeping stable ids,
/// precomputed blur membership, hit regions, keep-focus regions, and commit counter
/// in lockstep.
#[derive(Default)]
pub struct ShellOverlays {
    slots: Vec<OverlaySlot>,
    ids: Vec<smithay::backend::renderer::element::Id>,
    blur_ids: Vec<smithay::backend::renderer::element::Id>,
    rects: Vec<smithay::utils::Rectangle<i32, Logical>>,
    pub hits: Vec<smithay::utils::Rectangle<i32, Logical>>,
    blur: Vec<smithay::utils::Rectangle<i32, Logical>>,
    pub keep_focus: Vec<smithay::utils::Rectangle<i32, Logical>>,
    commit: smithay::backend::renderer::utils::CommitCounter,
}

impl ShellOverlays {
    /// Update the overlay geometry and hit regions. Returns `false` when the
    /// payload is identical to the previous update so callers skip redundant
    /// focus refreshes and frame damage.
    pub(crate) fn update(
        &mut self,
        rects: Vec<smithay::utils::Rectangle<i32, Logical>>,
        hits: Vec<smithay::utils::Rectangle<i32, Logical>>,
        blur: Vec<smithay::utils::Rectangle<i32, Logical>>,
        keep_focus: Vec<smithay::utils::Rectangle<i32, Logical>>,
    ) -> bool {
        if self.rects == rects
            && self.hits == hits
            && self.blur == blur
            && self.keep_focus == keep_focus
        {
            return false;
        }
        self.hits = hits;
        self.blur = blur;
        self.keep_focus = keep_focus;
        self.commit.increment();
        fit_overlay_ids(&mut self.ids, &mut self.blur_ids, rects.len());
        self.slots.clear();
        self.slots
            .extend(rects.iter().enumerate().map(|(at, &rect)| OverlaySlot {
                rect,
                id: self.ids[at].clone(),
                blur_id: self.blur.contains(&rect).then(|| self.blur_ids[at].clone()),
            }));
        self.rects = rects;
        true
    }

    pub(crate) fn slots(&self) -> &[OverlaySlot] {
        &self.slots
    }

    pub(crate) fn commit(&self) -> smithay::backend::renderer::utils::CommitCounter {
        self.commit
    }
}

/// Keep two id lists the same length as a rectangle list, by position.
///
/// Growing mints only the ids that are missing, and shrinking drops the ones
/// past the end rather than draining and re-minting: a list that oscillates in
/// length would otherwise churn new element ids — and new full-frame damage —
/// every time it dips. The overlay ids and the blur ids are fitted together so
/// they cannot drift out of step, but they are separate lists because an effect
/// and the texture drawn over it must never share an id.
fn fit_overlay_ids(
    overlay: &mut Vec<smithay::backend::renderer::element::Id>,
    blur: &mut Vec<smithay::backend::renderer::element::Id>,
    len: usize,
) {
    while overlay.len() < len {
        overlay.push(smithay::backend::renderer::element::Id::new());
    }
    while blur.len() < len {
        blur.push(smithay::backend::renderer::element::Id::new());
    }
    overlay.truncate(len);
    blur.truncate(len);
}

#[cfg(test)]
mod overlay_id_tests {
    use super::fit_overlay_ids;

    /// The bug this guards: the blur element and the shell texture sharing an
    /// id, which made Smithay's damage tracker call `capture_framebuffer` on
    /// the texture — a type with no such override — and panic on the first
    /// frame the floating bar was up.
    #[test]
    fn the_blur_ids_never_collide_with_the_overlay_ids() {
        let mut overlay = Vec::new();
        let mut blur = Vec::new();
        fit_overlay_ids(&mut overlay, &mut blur, 4);
        assert_eq!(overlay.len(), 4);
        assert_eq!(blur.len(), 4);
        for id in &overlay {
            assert!(!blur.contains(id), "an overlay id was reused for a blur");
        }

        // Kept by position: a shrink and a regrow must not remint the ids that
        // survived, or every overlay would damage the whole screen each time
        // the list changed length.
        let first = overlay[0].clone();
        let first_blur = blur[0].clone();
        fit_overlay_ids(&mut overlay, &mut blur, 1);
        fit_overlay_ids(&mut overlay, &mut blur, 3);
        assert_eq!(overlay[0], first);
        assert_eq!(blur[0], first_blur);
        assert!(!overlay.contains(&first_blur));
    }

    #[test]
    fn shell_overlays_update_keeps_ids_and_tracks_commit_and_blur() {
        use super::ShellOverlays;
        use smithay::utils::{Logical, Rectangle};

        let mut overlays = ShellOverlays::default();
        let rect = Rectangle::<i32, Logical>::from_size((100, 40).into());
        assert!(overlays.update(vec![rect], vec![rect], vec![rect], Vec::new(),));
        let commit_1 = overlays.commit();
        let slot_id = overlays.slots()[0].id.clone();
        let blur_id = overlays.slots()[0]
            .blur_id
            .clone()
            .expect("blurred rect has blur_id");
        assert_ne!(slot_id, blur_id);

        // Identical update is a no-op and does not advance commit.
        assert!(!overlays.update(vec![rect], vec![rect], vec![rect], Vec::new(),));
        assert_eq!(overlays.commit(), commit_1);

        // Removing blur keeps position id stable and drops blur_id.
        assert!(overlays.update(vec![rect], vec![rect], Vec::new(), Vec::new()));
        assert_ne!(overlays.commit(), commit_1);
        assert_eq!(overlays.slots()[0].id, slot_id);
        assert!(overlays.slots()[0].blur_id.is_none());
    }
}

#[cfg(test)]
mod live_lock_walk_tests {
    /// Every per-frame walk over `lock_surfaces` must keep only the live ones,
    /// or go through [`super::ViewportState::live_lock_surfaces`].
    ///
    /// A locker that exits without unlocking leaves its surfaces in the map
    /// until the housekeeping sweep, and a destroyed `WlSurface` must not be
    /// walked: `with_surfaces_surface_tree` and `send_frames_surface_tree`
    /// reach into its state and panic in Smithay's `lock_user_data` unwrap.
    /// `LockSurface` cannot be built in a unit test — its constructor is
    /// `pub(crate)` in Smithay — so the invariant is checked against the
    /// source the walks are written in.
    #[test]
    fn every_lock_surface_walk_keeps_the_live_ones() {
        for (name, whole) in [
            ("state/frame_barriers.rs", include_str!("frame_barriers.rs")),
            ("state/frame_clock.rs", include_str!("frame_clock.rs")),
            ("state/render_frame.rs", include_str!("render_frame.rs")),
            ("state.rs", include_str!("../state.rs")),
        ] {
            let source = whole.split("#[cfg(test)]").next().unwrap_or(whole);
            let lines: Vec<&str> = source.lines().collect();
            for (at, line) in lines.iter().enumerate() {
                if !line.contains(".values()") {
                    continue;
                }
                let lo = at.saturating_sub(2);
                let hi = (at + 3).min(lines.len());
                let window = lines[lo..hi].join("\n");
                if !window.contains("lock_surfaces") {
                    continue;
                }
                assert!(
                    window.contains("filter(") || window.contains("live_lock_surfaces"),
                    "{name}:{} walks lock_surfaces without keeping only the live ones",
                    at + 1
                );
            }
        }

        // The winit presentation-feedback walk does not touch the map directly;
        // its frame-callback walk delegates to `send_unthrottled_output_frames`
        // in `state/frame_clock.rs`, which also uses `live_lock_surfaces()`.
        let winit = include_str!("../winit.rs");
        assert!(
            !winit.contains(".lock_surfaces"),
            "winit.rs must enumerate lock screens through live_lock_surfaces()"
        );
        assert!(
            winit.matches("live_lock_surfaces()").count() >= 1,
            "winit's lock-screen walk must use live_lock_surfaces()"
        );
        let frame_clock = include_str!("frame_clock.rs");
        assert!(
            frame_clock.contains("self.live_lock_surfaces()"),
            "frame_clock.rs must enumerate lock screens through live_lock_surfaces()"
        );
    }

    /// The shell's pages and the wallpaper terminal are walked by the same
    /// passes as the lock surfaces, and a destroyed `WlSurface` panics the
    /// walk the same way. Their destroy handlers drop them as they die, but
    /// that is bookkeeping rather than the direct check above: every walk
    /// over one of these lists keeps only the live ones too, through the
    /// borrowed `live_shell_pages` / `live_wallpapers` iterators.
    ///
    /// That includes the backends, which walk the same lists for a different
    /// reason: presentation feedback, dmabuf feedback, scanout recording and
    /// frame callbacks are per-frame passes in `udev.rs` and `winit.rs` too.
    /// Naming only the state files left eight raw walks in those two — a
    /// destroyed shell or wallpaper surface reached a feedback or
    /// frame-callback walk in the backend, which panics in Smithay the same
    /// way it does anywhere else. The list is per-file rather than "wherever
    /// a surface list is walked" because the accessors are defined in
    /// `shell_client.rs` and `background.rs`, and a definition is not a walk.
    ///
    /// The allocating `shell_client_surfaces()` / `background_surfaces()`
    /// accessors are forbidden on these per-frame walks: each allocated a
    /// `Vec<WlSurface>` and cloned every handle per output per presented
    /// frame. A walk that needs the live set uses the borrowed iterator.
    ///
    /// `background_surface_for` is the same rule for one screen's wallpaper:
    /// it is asked per output, so it yields one surface rather than a list and
    /// its callers filter it inline instead of through a borrowed iterator.
    /// `render_frame.rs` builds the frame's wallpaper from it, and was the one
    /// walk that handed the result straight to the renderer.
    #[test]
    fn every_client_surface_walk_keeps_the_live_ones() {
        for (name, whole) in [
            ("state/frame_barriers.rs", include_str!("frame_barriers.rs")),
            ("state/frame_clock.rs", include_str!("frame_clock.rs")),
            ("state/render_frame.rs", include_str!("render_frame.rs")),
            ("udev.rs", include_str!("../udev.rs")),
            ("winit.rs", include_str!("../winit.rs")),
            ("headless.rs", include_str!("../headless.rs")),
        ] {
            let source = whole.split("#[cfg(test)]").next().unwrap_or(whole);
            let lines: Vec<&str> = source.lines().collect();
            for (at, line) in lines.iter().enumerate() {
                for allocating in ["shell_client_surfaces()", "background_surfaces()"] {
                    assert!(
                        !line.contains(allocating),
                        "{name}:{} walks {allocating} on a per-frame pass; use the borrowed \
                         live_shell_pages()/live_wallpapers() iterator",
                        at + 1
                    );
                }
                let Some(needle) = ["background_surface_for("]
                    .into_iter()
                    .find(|needle| line.contains(needle))
                else {
                    continue;
                };
                // A single-surface walk filters on the line after the
                // accessor, inside the same chain, so look past the call.
                let hi = (at + 4).min(lines.len());
                let window = lines[at..hi].join("\n");
                assert!(
                    window.contains("IsAlive::alive"),
                    "{name}:{} walks {needle} without keeping only the live ones",
                    at + 1
                );
            }
        }
        // And the per-frame passes actually use the borrowed iterators — the
        // fix is not merely the absence of the allocating accessors.
        for (name, whole) in [
            ("state/frame_clock.rs", include_str!("frame_clock.rs")),
            ("udev.rs", include_str!("../udev.rs")),
            ("winit.rs", include_str!("../winit.rs")),
        ] {
            let source = whole.split("#[cfg(test)]").next().unwrap_or(whole);
            assert!(
                source.contains("live_shell_pages()"),
                "{name} must walk the shell's pages through the borrowed iterator"
            );
        }
        let udev = include_str!("../udev.rs");
        let udev = udev.split("#[cfg(test)]").next().unwrap_or(udev);
        assert!(
            udev.contains("live_wallpapers()"),
            "udev.rs must walk the wallpapers through the borrowed iterator"
        );
        let clock = include_str!("frame_clock.rs");
        let clock = clock.split("#[cfg(test)]").next().unwrap_or(clock);
        assert!(
            clock.contains("live_wallpapers()"),
            "frame_clock.rs must walk the wallpapers through the borrowed iterator"
        );
    }
}

#[cfg(test)]
mod barrier_walk_tests {
    /// `released_barriers` lets go of barriers on windows, layer surfaces, the
    /// shell's client surfaces, live lock screens and the wallpaper terminal.
    /// The detector that decides whether to arm the fallback tick has to
    /// examine every one of those collections, or the first fifo or
    /// commit-timing client of an omitted kind blocks with no damage, no frame
    /// and so no vblank to release it — and on headless there is no release
    /// path at all.
    #[test]
    fn the_barrier_detector_walks_every_collection_the_releaser_does() {
        let source = include_str!("frame_barriers.rs");
        let start = source
            .find("pub fn barriers_outstanding")
            .expect("barriers_outstanding in the source");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = &rest[..end];

        for needle in [
            "self.space.elements()",
            "layer_map_for_output",
            "self.live_shell_pages()",
            "self.live_lock_surfaces()",
            "self.live_wallpapers()",
        ] {
            assert!(
                body.contains(needle),
                "barriers_outstanding does not look at {needle}"
            );
        }
    }

    #[test]
    fn barriers_outstanding_short_circuits_and_avoids_per_frame_surface_vecs() {
        let source = include_str!("frame_barriers.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let detector = method(source, "pub fn barriers_outstanding");
        assert!(
            detector.matches("if !waiting.get() {").count() >= 4,
            "barriers_outstanding must guard subsequent collection walks with `if !waiting.get()`"
        );
        assert!(
            detector.matches("break").count() >= 5,
            "barriers_outstanding must break out of every outer loop once waiting == true"
        );
        assert!(
            !detector.contains("shell_client_surfaces()")
                && !detector.contains("background_surfaces()"),
            "barriers_outstanding must use borrowed iterators instead of allocating Vec<WlSurface>"
        );

        let releaser = method(source, "fn released_barriers");
        assert!(
            releaser.contains("self.lock_surfaces")
                && releaser.contains("let output_name = output.name();")
                && releaser.contains(".get(&output_name)")
                && !releaser.contains(".lock_surfaces\n            .values()"),
            "released_barriers must filter lock_surfaces to output.name() instead of scanning all outputs"
        );
        assert!(
            !releaser.contains("shell_client_surfaces()")
                && !releaser.contains("background_surfaces()"),
            "released_barriers must use borrowed iterators instead of allocating Vec<WlSurface>"
        );

        let dirty = method(source, "pub fn mark_output_dirty");
        let name_at = dirty
            .find("let name = output.name();")
            .expect("hoisted output name");
        let filter_at = dirty.find(".filter(|(_, source)|").expect("mirror filter");
        assert!(
            name_at < filter_at,
            "mark_output_dirty must hoist output.name() outside the iterator filter"
        );
    }

    /// The text of one method, from its signature to the closing brace at
    /// impl indent. The neighboring tests slice to the next `pub fn`; this
    /// one needs the private helper too, so it cuts at the brace instead.
    fn method<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("{signature} in the source"));
        let rest = &source[start..];
        let end = rest.find("\n    }").unwrap_or(rest.len());
        &rest[..end]
    }

    /// A barrier request is noticed on the committing surface (a pre-commit
    /// hook, before the protocol hooks and before a commit can block), so the
    /// per-commit arming and the per-vblank release walk are skipped on a
    /// desk where no client has ever used wp-fifo or wp-commit-timing. The
    /// full walk over every collection survives for the quiet-stretch check.
    #[test]
    fn barrier_arming_skips_the_full_walk_until_a_surface_asks() {
        let barriers = include_str!("frame_barriers.rs");
        let source = barriers.split("#[cfg(test)]").next().unwrap_or(barriers);
        let arm = method(source, "pub fn arm_barrier_tick");
        let gate = arm
            .find("if !self.barrier_ever_armed.get() {")
            .expect("arm_barrier_tick must gate on barrier activity");
        let walk = arm
            .find("if !self.barriers_outstanding() {")
            .expect("the arm still consults barriers_outstanding");
        assert!(
            gate < walk,
            "the unknown-desk gate must come before the surface-tree walk"
        );

        let note = method(source, "pub fn note_barrier_request");
        for needle in [
            "FifoCachedState",
            "FifoBarrierCachedState",
            "CommitTimerBarrierStateUserData",
            "CommitTimerStateUserData",
            "self.barrier_ever_armed.set(true)",
        ] {
            assert!(
                note.contains(needle),
                "note_barrier_request must inspect {needle} on the committing surface"
            );
        }

        let activity = method(source, "pub fn barrier_activity");
        assert!(
            activity.contains("self.barrier_ever_armed.get()"),
            "barrier_activity answers from the flag a notice sets"
        );

        let compositor = include_str!("../handlers/compositor.rs");
        let compositor = compositor
            .split("#[cfg(test)]")
            .next()
            .unwrap_or(compositor);
        let hook_at = compositor
            .find("fn new_surface(&mut self, surface: &WlSurface)")
            .expect("new_surface");
        let hook = &compositor[hook_at..];
        let hook = &hook[..hook.find("\n    fn commit(").expect("commit")];
        assert!(
            hook.contains("state.note_barrier_request(surface);")
                && hook.contains("state.arm_barrier_tick();"),
            "the per-surface pre-commit hook must notice and arm the tick"
        );

        let udev = include_str!("../udev.rs");
        let udev = udev.split("#[cfg(test)]").next().unwrap_or(udev);
        let vblank_at = udev.find("pub fn on_vblank").expect("on_vblank");
        let vblank = &udev[vblank_at..];
        let vblank = &vblank[..vblank.find("pub fn render(").expect("render")];
        let gate = vblank
            .find("if self.barrier_activity() {")
            .expect("on_vblank must gate release_frame_barriers");
        let release = vblank
            .find("self.release_frame_barriers(&output, at);")
            .expect("the release walk");
        assert!(
            gate < release,
            "the per-vblank release walk must be behind the activity gate"
        );

        let winit = include_str!("../winit.rs");
        let winit = winit.split("#[cfg(test)]").next().unwrap_or(winit);
        assert!(
            winit.contains("if state.barrier_activity() {"),
            "winit's per-redraw release walk must be gated too"
        );
    }

    /// The quiet stretch is a second of wall time, however fast the fastest
    /// output is.
    ///
    /// The barrier tick is armed at the fastest output's period
    /// (`arm_barrier_tick` → `frame_interval`), so a stretch counted in
    /// ticks is a second at 60 Hz and a quarter of one at 240 Hz — the
    /// clock stopped after ~250 ms of empty rounds on a 240 Hz desk.
    /// `QUIET` is a `Duration` and the stretch is stamped with an
    /// `Instant`, so the number of ticks in it no longer matters. Asserted
    /// against the source, because a `ViewportState` cannot be built in a
    /// unit test.
    #[test]
    fn the_barrier_quiet_stretch_is_elapsed_time_not_ticks() {
        let barriers = include_str!("frame_barriers.rs");
        let barriers = barriers.split("#[cfg(test)]").next().unwrap_or(barriers);
        let tick = method(barriers, "pub(super) fn release_barriers");
        let settle = method(barriers, "fn settle_barrier_tick");

        // Both endings of the tick — the round that walked a screen and the
        // one that deferred to every vblank — decide whether to re-arm here,
        // so a round cannot skip the stretch by returning early.
        assert!(
            tick.contains("self.settle_barrier_tick("),
            "the tick must decide whether to re-arm through settle_barrier_tick"
        );
        assert!(
            settle.contains("self.barrier_quiet_since"),
            "the quiet stretch must be stamped with an instant"
        );
        assert!(
            settle.contains("since.elapsed() >= Self::QUIET"),
            "the stretch must be judged by elapsed wall time"
        );
        assert!(
            !settle.contains("barrier_quiet.saturating_add"),
            "the quiet stretch must not be counted in ticks"
        );
        assert!(
            !settle.contains("self.barrier_quiet < Self::QUIET"),
            "the stop decision must not compare a tick count"
        );

        let config = include_str!("config_apply.rs");
        assert!(
            config.contains("const QUIET: std::time::Duration"),
            "QUIET must be a duration, not a number of ticks"
        );
    }

    /// A round that deferred to every screen's own vblank is still a round of
    /// the clock, and it has to reach the stop condition the other ending
    /// uses.
    ///
    /// The `walked == 0` branch is taken by every round on a desk with no
    /// outputs at all, and by every round on one whose screens are all
    /// flipping — a fifo or commit-timing client painting flat out, and
    /// equally the same desk after the last such client has exited. Re-arming
    /// from inside that branch, as it used to, is a timer that wakes the loop
    /// at the refresh rate for the life of the session and releases nothing;
    /// `barrier_ever_armed` was never given back there either, so
    /// `barriers_outstanding` kept answering yes without walking.
    #[test]
    fn the_deferred_round_reaches_the_stop_condition() {
        let barriers = include_str!("frame_barriers.rs");
        let barriers = barriers.split("#[cfg(test)]").next().unwrap_or(barriers);
        let tick = method(barriers, "pub(super) fn release_barriers");
        let at = tick
            .find("if walked == 0 {")
            .expect("the walked == 0 branch in release_barriers");
        let branch = &tick[at + "if walked == 0 {".len()..];
        // The branch body is indented one level deeper than the `if`, so its
        // closing brace is the first one at the `if`'s own indent.
        let end = branch.find("\n        }").unwrap_or(branch.len());
        let branch = &branch[..end];

        assert!(
            branch.contains("settle_barrier_tick("),
            "the deferred round must decide whether to re-arm through settle_barrier_tick"
        );
        assert!(
            !branch.contains("self.arm_barrier_tick()"),
            "the deferred round must not re-arm unconditionally"
        );
    }
}
