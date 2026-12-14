// SPDX-License-Identifier: GPL-3.0-or-later
//
// Event delivery, frame callbacks, frame clocks and conditional rendering.

use super::*;

/// Whether a vblank is already doing the invitations' job.
///
/// `on_vblank` invites the clients on an output the moment its frame reaches
/// the screen, which is the right moment and the right rate. The frame clock
/// exists for when that is not happening at all — nested, headless, or a desk
/// so still that nothing has been submitted and so no vblank is coming.
///
/// Sending from both is not redundancy. The client is asked twice per frame
/// period and paints twice, and the compositor shows one of the two: a 60 Hz
/// screen measured a client at 120 fps with half of its work discarded before
/// anyone saw it. So the two sources are exclusive, and this is the rule that
/// keeps them so.
///
/// Two frame periods of slack, so the clock takes over promptly when the chain
/// really has stopped without racing it when it has not.
///
/// Split out of [`ViewportState::frame_tick`] because a `ViewportState` cannot
/// be built in a unit test, and which of the two sources is allowed to send is
/// the half of the coalescing rule that has been got wrong before.
pub(crate) fn vblank_is_driving(
    last_vblank: Option<std::time::Instant>,
    now: std::time::Instant,
    frame_interval: std::time::Duration,
) -> bool {
    // Saturating, not `elapsed()`: the timestamp is this compositor's own and
    // cannot be in the future, but a subtraction that panics on a clock that
    // steps backwards is a compositor that dies rather than one that invites
    // a frame early.
    last_vblank.is_some_and(|at| now.saturating_duration_since(at) < frame_interval * 2)
}

/// Whether a frame-clock tick owes a follow-up pass.
///
/// `asked` is a request that landed while this tick was running: it has not
/// been served by this pass, because the pass had already taken its copy of
/// the pending flag, so it is the *next* pass or it is a client left waiting.
/// `needs_render` and `dirty_outputs` are work the tick itself could not
/// finish. None of the three on an empty desk is the clock stopping, which is
/// the difference between a frame clock and the busy loop it replaced.
pub(crate) fn tick_rearms(asked: bool, needs_render: bool, dirty_outputs: usize) -> bool {
    asked || needs_render || dirty_outputs > 0
}

impl ViewportState {
    /// Send an event to everything listening: the socket clients and the
    /// shell.
    ///
    /// The shell is not a socket client — it is spoken to through JavaScript —
    /// so anything that only broadcasts on the socket is invisible to the one
    /// thing that draws the desktop.
    ///
    /// The socket leg filters [`Event::is_private`] events down to trusted
    /// clients (see `Ipc::broadcast`); the in-process pages posted to below
    /// are part of this process and always receive everything.
    pub fn notify(&mut self, event: &Event) {
        // A gesture update is cumulative, so anything already waiting is
        // older than this event and has to arrive first: a button press must
        // not overtake the motion it followed, and a `gesture.end` must not
        // overtake the last update of the sequence it ends. The end of a loop
        // turn flushes whatever is left without another event to carry it.
        self.flush_pending_gesture();
        self.post(event);
    }

    /// Answer one client alone, rather than broadcasting to everything
    /// listening.
    ///
    /// A query is one client asking a question; its answer belongs on that
    /// connection and nowhere else. Broadcasting it through [`Self::notify`]
    /// let any same-user client that `reads_only` lets ask make the
    /// compositor replay the whole config and window list, or a history, to
    /// the desktop shell and every other subscriber as often as it liked.
    /// Client zero is the in-process shell and has no socket connection of
    /// its own, so its answer still goes through `notify`. Private events
    /// stay private: an untrusted socket client is not sent one even when it
    /// asks for it by name, matching the broadcast filter in
    /// `Ipc::broadcast`.
    pub fn answer(&mut self, client: u64, event: &Event) {
        if client == 0 {
            self.notify(event);
        } else if event.is_private() && !self.client_is_trusted(client) {
            tracing::debug!("not answering untrusted client {client} with a private event");
        } else {
            self.ipc.send_to(client, event);
        }
    }

    /// Send the newest coalesced gesture update, if one is waiting.
    ///
    /// Live touchpad gestures replace one IPC event per libinput report with
    /// one per event-loop turn; only the last cumulative sample before a frame
    /// can be observed, so this is lossless. Called by the main loop after
    /// each dispatch; [`Self::notify`] calls it too, ahead of any other event.
    pub(crate) fn flush_pending_gesture(&mut self) {
        let Some(event) = self.pending_gesture.take() else {
            return;
        };
        self.post(&event);
    }

    /// Send one event to every listener, without draining the coalescer first.
    fn post(&mut self, event: &Event) {
        // A shell connection is trusted at accept, when its kernel-reported
        // pid is matched against `shell_clients`. Re-affirm that here for a
        // connection that raced the shell's registration, so the broadcast
        // filter and `ViewportState::client_is_trusted` cannot disagree about
        // a client that is a supervised shell.
        if event.is_private() {
            let ids: Vec<u64> = self.ipc.client_ids().collect();
            for id in ids {
                if self.shell_for_client(id).is_some() {
                    self.ipc.mark_trusted(id);
                }
            }
        }
        self.ipc.broadcast(event);
        #[cfg(feature = "wpe")]
        for page in &self.shells {
            // Both directions, because a message that is sent and one that
            // arrives look the same from here and only one of them explains a
            // shell that draws its wallpaper and nothing else.
            tracing::debug!("to shell: {event:?}");
            if let Err(e) = page.engine.post(event) {
                tracing::warn!("could not post to the shell: {e:#}");
            }
        }
    }

    /// Half of one output's own frame period.
    ///
    /// `frame_interval` is the *fastest* output's, and standing it in here
    /// paced a 60 Hz screen's invitations at 240 Hz once the walk below
    /// noticed nothing — the throttle threw away three invitations in four,
    /// which is the cost this half-period scheme exists to keep off the
    /// ordinary case. An output with no mode keeps the desk's interval, which
    /// is what a headless output has.
    ///
    /// Visible to the whole state module, because this is one output's period
    /// and every per-output question wants the same answer: `frame_barriers`
    /// compares a commit-timing release against it, and a themed cursor's next
    /// frame (`arm_cursor_frame`) may not be scheduled sooner than the screen
    /// under it can present. It is a function rather than a bare `Duration`
    /// because the answer changes with the output.
    pub(crate) fn frame_interval_of(&self, output: &Output) -> std::time::Duration {
        output
            .current_mode()
            .map(|mode| {
                std::time::Duration::from_nanos(1_000_000_000_000 / mode.refresh.max(1) as u64)
            })
            .unwrap_or_else(|| self.frame_interval())
    }

    /// Invite the surfaces on an output to draw their next frame.
    ///
    /// Split out of the render pass because a frame callback is not a thing
    /// that happens *because* the compositor drew. It is the compositor
    /// saying "now would be a good time", and a client that paints only when
    /// invited has no other way to hear it.
    pub fn send_frame_callbacks(&mut self, output: &Output, at: std::time::Duration) {
        // Half a frame, not a whole one.
        //
        // Smithay drops an invitation unless more than `throttle` has passed
        // since the last one, strictly greater. Set to the refresh period
        // exactly, that is a knife edge laid on top of a clock that jitters:
        // an invitation arriving a microsecond early is not held back, it is
        // thrown away, and the client waits an entire further frame.
        //
        // What that cost was a constant fraction rather than a constant
        // amount, which is what made it so hard to read as a timing bug. A
        // client that drew on every invitation got 50.3fps of 60, 101.8 of
        // 120, and 203.4 of 239.76 — 85% at every rate, while the compositor
        // sat at 3.6% of a core and flipped on every single vblank. It was
        // never short of time. It was being told to draw five times out of
        // six.
        //
        // Half a period leaves the throttle doing its actual job — an
        // occluded surface still cannot be invited faster than twice a frame —
        // without standing exactly where the jitter falls.
        let throttle = Some(self.frame_interval_of(output) / 2);

        // Who was actually waiting to be told. Counted before the send,
        // because the send is what empties the queue. See `FrameLog::wanted`.
        if self
            .udev
            .as_ref()
            .and_then(|udev| udev.frame_log.as_ref())
            .is_some()
        {
            use smithay::wayland::compositor::SurfaceAttributes;
            let mut waiting = 0u32;
            for window in self.space.elements_for_output(output) {
                let mut asked = false;
                window.with_surfaces(|_, states| {
                    let queued = states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .frame_callbacks
                        .len();
                    asked |= queued > 0;
                });
                if asked {
                    waiting += 1;
                }
            }
            if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
                log.wanted += waiting;
            }
        }
        // This output's windows, at this output's pace. `space.elements()`
        // walked every window on the desktop per vblank per output — the same
        // over-walk the render paths had and shed — and a 240 Hz monitor
        // beside a 60 Hz one invited the 60 Hz clients four times as often as
        // their screen could show.
        for window in self.space.elements_for_output(output) {
            window.send_frame(output, at, throttle, |_, _| Some(output.clone()));
        }
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.send_frame(output, at, throttle, |_, _| Some(output.clone()));
        }
        // As in `released_barriers`: a locker that has exited leaves surfaces
        // that no longer exist, and walking one panics. Through
        // `live_lock_surfaces` rather than an inline filter, so the four passes
        // that walk the map cannot drift apart about which surfaces still
        // exist.
        for lock in self.live_lock_surfaces() {
            smithay::desktop::utils::send_frames_surface_tree(
                lock.wl_surface(),
                output,
                at,
                throttle,
                |_, _| Some(output.clone()),
            );
        }
        // The out-of-process shell. It is not in the space and not in a layer
        // map, so nothing above reaches it — and a client that paints only when
        // invited and is never invited is a desktop that draws one frame and
        // stops.
        //
        // Every page, not only the desktop: a `--url` page on the first monitor
        // is as much a client waiting to be told to draw as the desktop on the
        // second.
        for surface in live_surfaces(self.shell_client_surfaces()) {
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                at,
                throttle,
                |_, _| Some(output.clone()),
            );
        }
        for surface in live_surfaces(self.background_surfaces()) {
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                at,
                throttle,
                |_, _| Some(output.clone()),
            );
        }
    }

    /// Keep inviting clients to draw for as long as any of them is drawing.
    ///
    /// Frame callbacks used to go out only at the end of a render pass, which
    /// worked by accident: the compositor rendered thousands of times a second
    /// whether or not anything had changed, so every client was invited
    /// constantly. Once renders were held to actual damage that engine went
    /// away, and with it every invitation — a client waiting on a callback to
    /// paint never painted, so it never made damage, so no render happened and
    /// no callback went out. The desktop froze solid and came back only on
    /// input, which forced a frame by another route.
    ///
    /// So the invitations get their own clock. It ticks at the refresh rate
    /// while clients are committing and stops when they stop, which is the
    /// difference between a frame clock and the busy loop it replaces.
    pub fn arm_frame_clock(&mut self) {
        // Recorded even when the clock is already running, so that the tick
        // this request lands behind is not the last one. See `frame_pending`.
        self.frame_pending = true;
        if self.frame_clock {
            return;
        }
        let interval = self.frame_interval();
        self.frame_clock = self.frame_timer.arm(&self.loop_handle, interval);
    }

    /// One turn of the frame clock: invite, draw, send.
    pub(super) fn frame_tick(&mut self) {
        self.frame_clock = false;
        let asked = std::mem::take(&mut self.frame_pending);

        let at = self.start_time.elapsed();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();

        // Only where no vblank is doing it, and asked of each screen with its
        // own two numbers. The rule lives in `vblank_is_driving`, where it can
        // be tested.
        //
        // It used to be asked once for the desk: the newest vblank on *any*
        // output, against the *fastest* output's period. Both halves are wrong
        // on a mixed desk. A 240 Hz monitor animating kept that one stamp
        // fresh and so silenced the clock for a 60 Hz screen whose own flip
        // chain had stopped — the case this clock exists for, left unfixed —
        // and a vblank a whole 60 Hz frame old was read against a 4 ms period
        // and called dead. What that leaves is a screen whose clients wait for
        // a callback the vblank will not send and the clock refuses to.
        // `release_barriers` had the same one-stamp bug on the fifo side and
        // was fixed per screen; this is the same decision on the other side of
        // the frame.
        let now = std::time::Instant::now();
        for output in &outputs {
            // This screen's own last flip, against this screen's own period.
            // A nested or headless session has no `udev` and so no stamp at
            // all, which is every invitation those sessions get.
            let own_vblank = self
                .udev
                .as_ref()
                .and_then(|udev| udev.last_vblank_of(output));
            if vblank_is_driving(own_vblank, now, self.frame_interval_of(output)) {
                continue;
            }
            self.send_frame_callbacks(output, at);
        }
        // Counted before the render, because this is the moment the clock is
        // about to do a vblank's job: every render driven from here is a
        // flip-vblank-flip chain that had stopped and is being restarted, and
        // this clock is slower than the screen. See `FrameLog`.
        if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
            log.restarts += 1;
        }
        // One render for everything that happened since the last tick.
        self.render_if_needed();
        let _ = self.display_handle.flush_clients();

        // Anything still owed a frame keeps the clock going; an empty desk
        // lets it stop. `asked` is what covers the surface whose invitation
        // this tick was too early to send — see `frame_pending`. Cleared
        // straight after, because the arming below *is* that follow-up and
        // treating it as a fresh request would leave the clock running for
        // ever.
        if tick_rearms(asked, self.needs_render, self.dirty_outputs.len()) {
            self.arm_frame_clock();
            self.frame_pending = false;
        }
    }

    /// Draw any output that has something new to show.
    ///
    /// Called from the outer loop rather than from wherever the change
    /// happened, so a commit that touches five subsurfaces costs one frame
    /// instead of five.
    pub fn render_if_needed(&mut self) {
        // Before the frame is composed from it: the renderer draws in the
        // space's order, so a stack still owed a `restack` here would be a
        // float drawn behind the window it belongs in front of, for as long as
        // that frame is on the screen.
        self.settle();

        let all = std::mem::take(&mut self.needs_render);
        let some = std::mem::take(&mut self.dirty_outputs);
        if !all && some.is_empty() {
            return;
        }
        // Drawing while the screens are off would queue a frame, and a queued
        // frame is what turns them back on.
        if self.udev.as_ref().map(|udev| udev.blanked).unwrap_or(false) {
            return;
        }
        // One fade/ghost snapshot for the whole round: advanced here, once,
        // before any output is built — not inside `frame_for`, which runs per
        // output and per capture and set the global flag from a screencopy.
        self.advance_fades();
        // Nested has no crtcs; that backend redraws continuously and takes
        // what it needs from the same shared frame description.
        if all {
            // Every output has something new. One list is enough: `render`
            // borrows `self` mutably, so the borrow of `udev` has to end
            // before the loop.
            let crtcs = self
                .udev
                .as_ref()
                .map(|udev| udev.ids())
                .unwrap_or_default();
            for crtc in crtcs {
                self.render(crtc);
            }
        } else {
            // The dirty set is already owned and names exactly this frame's
            // outputs, so consume it directly. `render` drops a stale
            // `OutputId` on its own lookup, so no filtering is needed here.
            for crtc in some {
                self.render(crtc);
            }
        }
    }

    /// Send unthrottled frame callbacks across every live surface population on
    /// `output`. Used by the nested (`winit`) and virtual (`headless`) backends
    /// after presenting or ticking a frame.
    pub(crate) fn send_unthrottled_output_frames(
        &self,
        output: &Output,
        at: std::time::Duration,
        all_space_windows: bool,
        all_backgrounds: bool,
    ) {
        let zero = Some(std::time::Duration::ZERO);
        if all_space_windows {
            for window in self.space.elements() {
                window.send_frame(output, at, zero, |_, _| Some(output.clone()));
            }
        } else {
            for window in self.space.elements_for_output(output) {
                window.send_frame(output, at, zero, |_, _| Some(output.clone()));
            }
        }
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.send_frame(output, at, zero, |_, _| Some(output.clone()));
        }
        for lock in self.live_lock_surfaces() {
            smithay::desktop::utils::send_frames_surface_tree(
                lock.wl_surface(),
                output,
                at,
                zero,
                |_, _| Some(output.clone()),
            );
        }
        for surface in live_surfaces(self.shell_client_surfaces()) {
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                at,
                zero,
                |_, _| Some(output.clone()),
            );
        }
        if all_backgrounds {
            for surface in live_surfaces(self.background_surfaces()) {
                smithay::desktop::utils::send_frames_surface_tree(
                    &surface,
                    output,
                    at,
                    zero,
                    |_, _| Some(output.clone()),
                );
            }
        } else if let Some(surface) = self
            .background_surface_for(output)
            .filter(|surface| smithay::utils::IsAlive::alive(*surface))
            .cloned()
        {
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                at,
                zero,
                |_, _| Some(output.clone()),
            );
        }
    }

    /// Send every toplevel the configure it has pending.
    ///
    /// Cheap to call on all of them: `send_pending_configure` is a no-op for a
    /// window whose pending state matches what it was last told.
    pub(crate) fn send_pending_configures(&mut self) {
        if self.configure_batch_depth > 0 {
            let ids: Vec<u32> = self
                .views
                .iter()
                .filter(|view| view.mapped && view.placed)
                .map(|view| view.id)
                .collect();
            for id in ids {
                self.queue_view_configure(id);
            }
            return;
        }
        for window in self.space.elements() {
            if let Some(toplevel) = window.toplevel() {
                if crate::shell_client::initial_configure_sent(toplevel) {
                    toplevel.send_pending_configure();
                }
            }
        }
    }
}

#[cfg(test)]
mod framing_tests {
    //! How a frame's invitations are *framed*: which of the two sources is
    //! allowed to send them, whether the clock keeps running afterwards, and
    //! that every population of surfaces that can ask for one is walked.
    //!
    //! A `ViewportState` cannot be built in a unit test — it owns a Wayland
    //! display, an IPC socket and, on this backend, the DRM device — so the
    //! two decisions that were inline in `frame_tick` were lifted out into
    //! [`super::vblank_is_driving`] and [`super::tick_rearms`], where they are
    //! pure functions of their inputs. The rest is checked against the source,
    //! the way the barrier and lock-surface walks are.

    use super::*;
    use std::time::{Duration, Instant};

    fn period_60() -> Duration {
        Duration::from_nanos(1_000_000_000 / 60)
    }

    /// The slice of `source` from `start` up to the next `end` after it.
    fn body_of<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
        let from = source
            .find(start)
            .unwrap_or_else(|| panic!("{start:?} is not in the source"));
        let rest = &source[from..];
        let len = rest
            .find(end)
            .unwrap_or_else(|| panic!("no {end:?} after {start:?}"));
        &rest[..len]
    }

    /// One surface is invited by one source, not two.
    ///
    /// `on_vblank` and the frame clock both know how to send frame callbacks,
    /// and a surface invited by both paints twice for every frame shown. That
    /// is not a theoretical cost: a 60Hz screen measured a client at 120fps
    /// with half of its work thrown away, and every later reading of "the
    /// client only gets 85% of the refresh" was taken on a desk where this
    /// rule was being got wrong in one of the two directions. Two periods is
    /// the slack: enough for the clock to take over promptly when the chain
    /// really has stopped, short enough that a desk whose last flip was a
    /// frame ago is left alone.
    #[test]
    fn framing_the_fallback_clock_stands_down_while_a_vblank_is_inviting() {
        let now = Instant::now();
        let period = period_60();

        assert!(
            vblank_is_driving(Some(now), now, period),
            "a vblank this instant is doing the job"
        );
        assert!(
            vblank_is_driving(Some(now), now + period, period),
            "one period of slack is still the vblank's"
        );
        assert!(
            !vblank_is_driving(Some(now), now + period * 2, period),
            "two periods without a flip is a chain that has stopped, and the clock is the only thing left"
        );
        assert!(
            !vblank_is_driving(None, now, period),
            "no vblank at all is every nested and headless session"
        );
        assert!(
            vblank_is_driving(Some(now + Duration::from_millis(1)), now, period),
            "a timestamp ahead of the clock must invite rather than panic"
        );
    }

    /// The clock decides each screen on that screen's own numbers.
    ///
    /// `frame_tick` used to ask one question for the whole desk: is the newest
    /// vblank on *any* output younger than the *fastest* output's period. Both
    /// halves of that are wrong on a mixed desk, and both fail in the same
    /// direction. A 240 Hz monitor animating kept the single stamp fresh, so a
    /// 60 Hz screen whose own flip chain had stopped never got the clock's
    /// invitations — the one failure this clock exists to cover, silenced by a
    /// screen the invitations were not for. And a 60 Hz screen's own vblank, a
    /// whole 16.6 ms old, was measured against a 4 ms period and called dead,
    /// inviting its clients on top of a vblank that was about to do it.
    ///
    /// It is the same one-stamp bug `release_barriers` had on the fifo side
    /// (`udev.last_vblank_of(output)` against `barrier_interval_of(output)`),
    /// so it is asserted the same way — against the source, because a
    /// `ViewportState` cannot be built in a unit test.
    #[test]
    fn framing_the_fallback_clock_asks_each_screen_about_its_own_vblank() {
        let source = include_str!("frame_clock.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let tick = body_of(
            source,
            "pub(super) fn frame_tick(",
            "/// Draw any output that has something new to show.",
        );

        assert!(
            tick.contains("udev.last_vblank_of(output)"),
            "the clock must ask about the screen it is about to invite"
        );
        assert!(
            tick.contains("self.frame_interval_of(output)"),
            "and judge that flip against that screen's own period"
        );
        assert!(
            !tick.contains("udev.last_vblank,"),
            "the newest vblank anywhere must not speak for a screen that has not flipped"
        );
        assert!(
            !tick.contains("self.frame_interval()"),
            "the fastest output's period must not stand in for this output's"
        );
        // In the walk, not before it: asked once outside the loop with a
        // per-output stamp would decide the whole desk on the first screen's
        // vblank, which is the same bug wearing a smaller hat.
        let walk = tick
            .find("for output in &outputs")
            .expect("frame_tick must walk the outputs");
        let asks = tick
            .find("udev.last_vblank_of(output)")
            .expect("the per-screen vblank question");
        assert!(
            asks > walk,
            "the vblank question must be asked inside the per-output walk"
        );
        let invites = tick
            .find("self.send_frame_callbacks(output, at)")
            .expect("the invitation");
        assert!(
            invites > asks,
            "each screen is only invited after it has failed the vblank test"
        );
    }

    /// The clock stops on an empty desk and keeps going while anything is
    /// owed.
    ///
    /// All three arms matter. `asked` is a request that landed while this tick
    /// was already running, so this pass did not serve it: dropping it is a
    /// client that asked to be invited and is never invited again, which is
    /// the freeze the clock exists to prevent. `needs_render` and the dirty
    /// set are work the tick itself could not finish. None of them is the
    /// clock stopping, and a clock that re-arms for a reason that is not here
    /// is the busy loop this replaced.
    #[test]
    fn framing_a_tick_rearms_only_while_something_is_owed() {
        assert!(
            tick_rearms(true, false, 0),
            "an unserved request is owed a pass"
        );
        assert!(
            tick_rearms(false, true, 0),
            "an undrawn frame is owed a pass"
        );
        assert!(
            tick_rearms(false, false, 2),
            "a dirty output is owed a pass"
        );
        assert!(
            !tick_rearms(false, false, 0),
            "an empty desk lets the clock stop"
        );
    }

    /// A request that lands behind a running tick becomes exactly one
    /// follow-up.
    ///
    /// Three lines implement this and all three are load-bearing.
    /// `arm_frame_clock` records the request *before* its early return, or a
    /// request arriving while the clock is armed is lost. `frame_tick` takes
    /// the flag rather than reading it, or the same request is served twice.
    /// And the rearm clears it again after arming, because that arming *is*
    /// the follow-up — leaving it set makes the next tick believe a client
    /// asked, which is a clock that never stops on a still desktop.
    #[test]
    fn framing_a_pending_request_becomes_one_follow_up() {
        let source = include_str!("frame_clock.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        let arm = body_of(
            source,
            "pub fn arm_frame_clock(",
            "/// One turn of the frame clock",
        );
        let record = arm
            .find("self.frame_pending = true;")
            .expect("arm_frame_clock must record the request");
        let early = arm
            .find("if self.frame_clock {")
            .expect("arm_frame_clock must stand down when already armed");
        assert!(
            record < early,
            "the request is recorded only when the clock is idle, so a request \
             that lands behind a running tick is lost"
        );

        let tick = body_of(
            source,
            "pub(super) fn frame_tick(",
            "/// Draw any output that has something new to show.",
        );
        assert!(
            tick.contains("std::mem::take(&mut self.frame_pending)"),
            "the tick must take the request, not merely read it"
        );
        let rearm_arms = tick
            .find("self.arm_frame_clock();")
            .expect("the rearm must arm the clock");
        let rearm_clears = tick
            .find("self.frame_pending = false;")
            .expect("the rearm must clear the request it consumed");
        assert!(
            rearm_arms < rearm_clears,
            "the follow-up must be armed before the request is cleared"
        );
        assert!(
            !tick[..rearm_arms].contains("self.frame_pending = false;"),
            "clearing the request anywhere but at the rearm drops a client's invitation"
        );
    }

    /// Every surface population that can ask for a frame callback is invited
    /// by every pass that sends them.
    ///
    /// There are five: the windows on this output, the layer surfaces, the
    /// lock screens, the shell's pages and the wallpaper terminals. Only the
    /// first two are in a `Space` or a layer map, which is the whole reason
    /// this is written down — the other three are surfaces that ask for a
    /// callback exactly like any client and are reached by nothing else, so a
    /// pass that forgets one starves it silently. That is `FIXES` #94, where
    /// the headless timer invited windows, the shell and the wallpaper but not
    /// the lock screens, and a headless locker waited for ever after its first
    /// buffer.
    ///
    /// The same goes for the surfaces that have been destroyed: a popup's
    /// container prunes itself, but the shell's pages, the wallpapers and the
    /// lock screens are held in collections whose entries outlive the client
    /// (see `live_surfaces` and `live_lock_surfaces`), and walking one panics
    /// inside Smithay rather than skipping it. All three passes go through
    /// those two accessors.
    #[test]
    fn framing_every_population_that_asks_for_a_frame_is_invited() {
        let clock = include_str!("frame_clock.rs");
        let clock = clock.split("#[cfg(test)]").next().unwrap_or(clock);
        let udev = include_str!("../udev.rs");

        // The fallback clock: per output, so a 60Hz screen is not invited at a
        // 240Hz stradle's pace.
        let fallback = body_of(
            clock,
            "pub fn send_frame_callbacks(",
            "/// Keep inviting clients to draw",
        );
        for needle in [
            "self.space.elements_for_output(output)",
            "layer_map_for_output",
            "self.live_lock_surfaces()",
            "self.shell_client_surfaces()",
            "self.background_surfaces()",
        ] {
            assert!(
                fallback.contains(needle),
                "the frame clock's invitation walk does not cover {needle}"
            );
        }

        // The nested and virtual backends' pass, which has no vblank to drive
        // it and so is the only invitation those sessions get.
        let unthrottled = body_of(
            clock,
            "pub(crate) fn send_unthrottled_output_frames(",
            "/// Send every toplevel the configure",
        );
        for needle in [
            "layer_map_for_output",
            "self.live_lock_surfaces()",
            "self.shell_client_surfaces()",
        ] {
            assert!(
                unthrottled.contains(needle),
                "the nested/headless invitation walk does not cover {needle}"
            );
        }
        assert!(
            unthrottled.contains("self.background_surfaces()")
                || unthrottled.contains("self.background_surface_for("),
            "the nested/headless invitation walk does not cover the wallpaper terminal"
        );

        // The DRM pass: invitations at the moment a frame reaches the screen.
        let vblank = body_of(
            udev,
            "// Frame callbacks, at most one per refresh per surface.",
            "self.space.refresh();",
        );
        for needle in [
            "self.space.elements_for_output(output)",
            "layer_map_for_output",
            "self.live_lock_surfaces()",
            "self.shell_client_surfaces()",
            ".background_surface_for(",
        ] {
            assert!(
                vblank.contains(needle),
                "the vblank invitation walk does not cover {needle}"
            );
        }
        // The render-pass throttle is this output's own half period, the same
        // value `send_frame_callbacks` uses — not the fastest output's whole
        // period, which Smithay's strict `>` comparison turns into ~15%
        // dropped invitations and which paces a 60 Hz screen at 240 Hz.
        assert!(
            vblank.contains("self.frame_interval_of(output) / 2"),
            "the render-pass throttle must be half of this output's own period"
        );
        assert!(
            !vblank.contains("Some(self.frame_interval()"),
            "the fastest output's whole period must not throttle this output"
        );
    }
}

#[cfg(test)]
mod frame_callback_walk_tests {
    /// The invitation walk covers this output's windows, at this output's
    /// pace.
    ///
    /// `send_frame_callbacks` used to iterate `self.space.elements()` — every
    /// window on the desktop — with a primary-scanout answer of
    /// `Some(output.clone())` for every surface, once per vblank of *this*
    /// output. On a 240 Hz monitor beside a 60 Hz one, the 60 Hz clients were
    /// invited at 240 Hz, rendered at 240, and had three frames in four
    /// discarded. The same bug in the render walks had already been fixed and
    /// pinned (`every_udev_lock_walk_keeps_the_live_ones`' neighbour,
    /// `the_per_frame_walks_cover_only_their_own_output`); this is that
    /// neighbour's walk.
    ///
    /// A `ViewportState` cannot be built in a unit test, so the invariant is
    /// checked against the source, the way the udev walks are.
    #[test]
    fn the_invitation_walk_covers_only_the_output_being_drawn() {
        let source = include_str!("frame_clock.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn send_frame_callbacks(")
            .expect("send_frame_callbacks");
        let rest = &source[start..];
        let end = rest
            .find("/// Keep inviting clients to draw")
            .expect("the end of send_frame_callbacks");
        let body = &rest[..end];

        assert!(
            body.contains("self.space.elements_for_output(output)"),
            "windows must be asked per output, not across the desktop"
        );
        assert!(
            !body.contains("self.space.elements()"),
            "the invitation walk must not iterate every window for every monitor"
        );
        // The throttle is the output's own period, not the fastest monitor's:
        // `frame_interval` is defined as the fastest output's, so asking it
        // here would pace a 60 Hz screen at 240 Hz even with the walk fixed.
        assert!(
            source.contains("fn frame_interval_of("),
            "the throttle must come from the output being drawn"
        );
        assert!(
            body.contains("self.frame_interval_of(output)"),
            "the invitation walk must ask the output being drawn for its own interval"
        );
        assert!(
            !body.contains("Some(self.frame_interval()"),
            "the fastest monitor's interval must not stand in for this output's"
        );
    }
}
