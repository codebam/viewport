// SPDX-License-Identifier: GPL-3.0-or-later
//
// PipeWire cast setup, target selection, rendering and portal handling.

use super::*;

/// Whether `VIEWPORT_UNSAFE_NO_CONSENT=1` permits the no-UI headless fallback.
///
/// Same debug-build-only rule as `VIEWPORT_IPC_TRUST_EXE` in `ipc.rs`: an
/// environment variable must not turn a missing consent UI into an
/// unconsented screen share in a shipped release build. A release build
/// refuses it and logs the refusal; a debug build honours it for the isolated
/// headless tests.
fn no_consent_allowed(value: Option<std::ffi::OsString>, debug_build: bool) -> bool {
    let requested = value.as_deref() == Some(std::ffi::OsStr::new("1"));
    if !debug_build {
        if requested {
            tracing::warn!(
                "VIEWPORT_UNSAFE_NO_CONSENT=1: refused — the headless no-consent \
                 screen-share fallback is debug-build only; build a debug binary to use it"
            );
        }
        return false;
    }
    requested
}

impl ViewportState {
    /// Start sharing an output, and say which PipeWire node to watch.
    ///
    /// The connection is made on the first request rather than at startup: a
    /// desktop nobody is sharing has no reason to hold one open, and a session
    /// without PipeWire should still be a working desktop.
    ///
    /// What comes back is everything the portal's answer is made of, minus
    /// the answer itself: the node does not exist yet — the daemon names the
    /// stream on its own clock, usually within a couple of milliseconds — so
    /// nothing here waits for it. The caller arms the promise that answers
    /// the reply when the name arrives and the deadline that refuses the
    /// share if it never does; see `begin_cast` and `finish_share`.
    fn start_cast(&mut self, source: crate::screencast::Source) -> anyhow::Result<BegunCast> {
        if self.pipewire.is_none() {
            let mut pipewire = crate::screencast::stream::Pipewire::new()?;
            // Wake the compositor when PipeWire says a consumer started
            // reading. Without it, a share that lost its consumer on a still
            // desktop stops its clock — `pace_casts` sees nobody reading and
            // nobody about to — and the reconnect produces no damage to ride
            // in on.
            match smithay::reexports::calloop::ping::make_ping() {
                Ok((ping, source)) => {
                    let inserted = self
                        .loop_handle
                        .insert_source(source, |(), _, state: &mut ViewportState| {
                            state.wake_casts()
                        });
                    if inserted.is_ok() {
                        pipewire.wake = Some(ping);
                    } else {
                        // No wake, so `pace_casts` keeps the slow start poll
                        // alive for a share whose consumer has gone away.
                        tracing::warn!("screencast: could not register the consumer wake");
                    }
                }
                Err(e) => tracing::warn!("screencast: no consumer wake: {e}"),
            }
            self.pipewire = Some(pipewire);
        }

        // Resolved once here for the name and the first size, and again on
        // every frame after: a following source names whatever is in front
        // now, and what that is will have changed by the second frame.
        let target = self
            .resolve_cast(&source)
            .ok_or_else(|| anyhow::anyhow!("there is nothing to share"))?;
        let name = self.cast_name(&source, &target);
        let size = self
            .target_size(&target)
            .ok_or_else(|| anyhow::anyhow!("{name} cannot be captured"))?;

        // Buffers the GPU can draw into, if this backend can allocate any.
        // Without them the stream falls back to shared memory, which costs a
        // whole screen off the GPU and back for every frame.
        let targets = self.cast_targets(size);
        let pipewire = self.pipewire.as_ref().expect("just connected");
        let wake = pipewire.wake_ping();
        let stream = pipewire.create_stream(&name, size, targets, wake)?;
        let arrival = stream.arrival();
        let stream_id = stream.id;
        let was_active = !self.casts.is_empty();
        self.casts.push(crate::screencast::Cast { source, stream });
        if !was_active {
            self.notify(&viewport_ipc::Event::ScreencastActive { active: true });
        }
        // The first frame goes out now rather than a period from now: nothing
        // has been shared yet, so there is no rate to keep and a viewer is
        // looking at a black rectangle. `pace_casts` starts the clock that
        // brings the second one round.
        self.cast_due = None;
        self.needs_render = true;
        self.pace_casts();
        Ok(BegunCast {
            arrival,
            stream_id,
            size,
            name,
        })
    }

    /// Allocate the buffers a stream will hand out.
    ///
    /// All of them or none: a stream with some of its buffers is one that
    /// stutters between the two paths, and the shared-memory fallback works
    /// whole.
    ///
    /// Only on the DRM backend. It is the one with a GPU allocator, and it is
    /// also the only one anybody shares a screen from — nested and headless
    /// are for testing, and both still stream through shared memory.
    fn cast_targets(
        &mut self,
        size: smithay::utils::Size<i32, smithay::utils::Physical>,
    ) -> Vec<smithay::backend::allocator::dmabuf::Dmabuf> {
        // Through the backend's own renderer, which is where the allocator
        // lives. Only reachable from outside the render path — see
        // `allocate_cast_targets`.
        let Some(mut udev) = self.udev.take() else {
            return Vec::new();
        };
        // DMA-BUF targets come from the Vulkan renderer's allocator; GLES has
        // no `Offscreen<Dmabuf>`, so a screen share under it takes the
        // shared-memory path instead of handing buffers over.
        let targets = match &mut udev.primary_mut().renderer {
            crate::udev::Gpu::Vulkan(renderer) => Self::allocate_cast_targets(renderer, size),
            _ => Vec::new(),
        };
        self.udev = Some(udev);
        targets
    }

    /// Allocate against a renderer that is already in hand.
    ///
    /// Taking the renderer rather than reaching for `self.udev`, because the
    /// render path has already moved it out of the state — it has to, to lend
    /// it out while calling back into the compositor. Reaching for it there
    /// found nothing and returned no buffers, and a stream with no buffers to
    /// offer advertises no DMA-BUF format at all: every renegotiation quietly
    /// dropped the share onto the shared-memory path, which is the readback
    /// per frame this was written to avoid. Nothing said so, because "could
    /// not allocate" and "this backend has no allocator" looked the same.
    pub(crate) fn allocate_cast_targets<R>(
        renderer: &mut R,
        size: smithay::utils::Size<i32, smithay::utils::Physical>,
    ) -> Vec<smithay::backend::allocator::dmabuf::Dmabuf>
    where
        R: Offscreen<smithay::backend::allocator::dmabuf::Dmabuf>,
    {
        let buffer_size: smithay::utils::Size<i32, smithay::utils::Buffer> =
            (size.w.max(1), size.h.max(1)).into();

        let mut targets = Vec::with_capacity(crate::screencast::stream::BUFFERS);
        for _ in 0..crate::screencast::stream::BUFFERS {
            // The same format the readback path used, which is what the stream
            // describes to the consumer: four bytes a pixel, no alpha, because
            // a screen is opaque and a consumer that reads the fourth byte as
            // alpha shows a transparent picture.
            match renderer.create_buffer(smithay::backend::allocator::Fourcc::Xrgb8888, buffer_size)
            {
                Ok(target) => targets.push(target),
                Err(e) => {
                    tracing::warn!("could not allocate a screencast buffer: {e}");
                    return Vec::new();
                }
            }
        }
        targets
    }

    /// Stop sharing whatever a session was showing.
    pub fn stop_cast(&mut self, node: u32) {
        if node == u32::MAX {
            return;
        }
        let before = self.casts.len();
        self.casts.retain(|cast| cast.stream.node_id() != node);
        if self.casts.len() != before {
            tracing::info!("stopped sharing on pipewire node {node}");
        }
        // Nothing is being shared any more, so the connection is not worth
        // holding — unless a share is still waiting for its node, which is a
        // live stream of its own and keeps it up until `finish_share` settles
        // that record.
        self.release_pipewire_if_idle();
        if before > 0 && self.casts.is_empty() {
            self.notify(&viewport_ipc::Event::ScreencastActive { active: false });
        }
        // Which also takes the deadline with it: a clock left armed for a
        // share nobody is watching is a desktop that never settles.
        self.pace_casts();
    }

    /// Let the PipeWire connection go when nothing is left that uses it.
    ///
    /// Both lists count: every entry in either holds a live stream of its own,
    /// one being watched and one whose node is still being waited on. Called
    /// from every site that can empty the last of them, because the connection
    /// is what keeps the daemon's stream proxies — and their fds — alive.
    fn release_pipewire_if_idle(&mut self) {
        if self.casts.is_empty() && self.pending_shares.is_empty() {
            self.pipewire = None;
        }
    }

    /// How often a share is worth a frame of its own.
    ///
    /// Compositing and reading back a screen is a full frame off the GPU —
    /// fifteen megabytes at 1440p — and doing it at the compositor's own rate
    /// made the desktop lag while a share was open. Thirty a second is what a
    /// screen share is watched at.
    ///
    /// One constant rather than one per call site: the four deliveries in
    /// `feed_casts_from` and the one in `draw_into_casts` have to agree on the
    /// rate, or a share is composited by one of them and handed over by
    /// another that thinks it is not due yet.
    pub(crate) const CAST_RATE: std::time::Duration = std::time::Duration::from_millis(33);

    /// How often a share that has not started yet is worth looking at.
    ///
    /// Its consumer connects on its own clock: PipeWire leaves the stream
    /// paused until something reads it, and that can be long after the
    /// compositor drew the frame the share started with. A still desktop has
    /// nothing else to bring the question round, so it gets asked — slowly,
    /// because until the answer changes there is nothing to composite.
    pub(crate) const CAST_START_POLL: std::time::Duration = std::time::Duration::from_millis(250);

    /// Ask for the next share frame on the share's own clock.
    ///
    /// This replaces `needs_render = true`, which asked for a frame on the
    /// *panel's* clock — the next turn of the frame clock, which on a 240Hz
    /// screen is four milliseconds away. A share wants one every thirty-three.
    /// What the difference cost was a frame built for every monitor on the
    /// desk eight times more often than any of them was shared, and thrown
    /// away by the damage tracker seven times out of eight.
    ///
    /// The old line was also only reached on a turn where a frame was actually
    /// due, so the turn after it found the gate shut, asked for nothing, and
    /// let the clock stop. A still desktop therefore delivered exactly one
    /// frame of a share and then nothing until the mouse moved — the freeze
    /// that line was written to prevent, arrived at from the other side.
    ///
    /// Idempotent, and safe to call from a render pass that served nothing: a
    /// deadline already in the future is left where it is.
    pub(crate) fn pace_casts(&mut self) {
        let reading = self.casts.iter().any(|cast| cast.stream.is_streaming());
        let starting = self.casts.iter().any(|cast| !cast.stream.has_drawn());
        // A share that has already drawn a frame and whose consumer has gone
        // away is waiting for a reconnect that produces no damage. When the
        // stream can wake the compositor itself, the reconnect is what brings
        // the question back and this clock can stay stopped — that is the case
        // the `streaming` flag was added to stop paying for. A connection
        // without a wake has only the poll, which is what keeps the slow
        // start poll alive so a returning consumer is noticed within
        // `CAST_START_POLL`.
        let can_wake = self.casts_can_wake();
        let drawn_and_paused = self
            .casts
            .iter()
            .any(|cast| !can_wake && cast.stream.has_drawn() && !cast.stream.is_streaming());
        if !Self::should_pace(reading, starting, drawn_and_paused) {
            // Nobody is watching, nobody is about to, and nothing here can
            // tell us when that changes. Waking a settled desktop thirty
            // times a second to be refused a frame is paying for it again.
            self.cast_due = None;
            return;
        }
        let now = std::time::Instant::now();
        // Already scheduled, and not yet due.
        if self.cast_due.is_some_and(|at| at > now) {
            return;
        }
        let rate = if reading {
            Self::CAST_RATE
        } else {
            Self::CAST_START_POLL
        };
        // Next due is one period after the *previous* deadline when there
        // is one — a slow render slips the share by the render's own
        // overrun, not by a whole fresh period on top of it. `cast_tick`
        // leaves its deadline in `cast_due` (see `set_prev_cast_due`), so
        // an overdue deadline here is that previous instant; `None` is a
        // first schedule or a wake, and gets a period from now.
        // `now.max(..)` keeps a deadline that fell more than one period
        // behind from firing a burst of catch-ups in a row.
        let previous = self.cast_due;
        let due = match previous {
            Some(prev) => now.max(prev + rate),
            None => now + rate,
        };
        self.cast_due = Some(due);
        self.arm_cast_tick(due.saturating_duration_since(now));
    }

    /// Whether a share here can wake the compositor when its consumer starts
    /// reading.
    ///
    /// True while the PipeWire connection has the ping `start_cast` registers;
    /// false means `pace_casts` has to keep polling for the reconnect itself.
    fn casts_can_wake(&self) -> bool {
        self.pipewire
            .as_ref()
            .is_some_and(crate::screencast::stream::Pipewire::wakes_compositor)
    }

    /// Whether the cast clock has anything to wait for.
    ///
    /// Three reasons to keep it running: somebody is reading, somebody might
    /// be about to, or a share has drawn before and its consumer has gone
    /// away with no way to say when it comes back. The last is only passed
    /// true when nothing can wake the compositor, so a stream that can is not
    /// polled for on a settled desktop.
    pub(crate) fn should_pace(reading: bool, starting: bool, drawn_and_paused: bool) -> bool {
        reading || starting || drawn_and_paused
    }

    /// Leave the deadline the next `pace_casts` anchors on, in `cast_due`.
    ///
    /// `cast_tick` used to clear `cast_due` outright, so the render below
    /// it — which reaches `feed_casts` → `pace_casts` — scheduled a fresh
    /// period from whenever the render *finished*, slipping the share's
    /// cadence by the render's own duration every frame. Clearing it to
    /// `None` here instead would restore exactly that. Leaving the tick's
    /// deadline in place lets `pace_casts` anchor the next one at
    /// `prev + rate`: a tick that fired on time finds its deadline due (or
    /// a hair early, past the `at > now` early-return), and the first pace
    /// after it re-anchors on that instant. A tick taken early — a consumer
    /// wake — leaves a deadline still in the future, and `pace_casts`
    /// keeps it rather than rescheduling.
    fn set_prev_cast_due(&mut self, due: Option<std::time::Instant>) {
        self.cast_due = due;
    }

    /// A consumer started reading; bring the frame round now.
    ///
    /// Called from the ping `start_cast` registered in the event loop when
    /// PipeWire changes a stream's state on its own thread. Taking the cast
    /// tick rather than waiting for the next one is what resumes a reconnect
    /// on an idle desktop immediately, and it is also what lets the render
    /// path renegotiate a source that resized while it was paused.
    fn wake_casts(&mut self) {
        if self.casts.is_empty() {
            return;
        }
        self.cast_tick();
    }

    /// Arm the screen-share tick, which is what brings the next frame round on
    /// a desktop nothing else is happening on.
    ///
    /// Its own timerfd rather than the frame clock's. The frame clock wakes at
    /// the panel's rate to invite clients to paint, and a share's deadline is
    /// eight times further out on a 240Hz screen: arming that clock for the
    /// share would either tick it too often or hold a client's invitation
    /// behind the share until the deadline passed. Neither clock has to know
    /// about the other this way.
    fn arm_cast_tick(&mut self, interval: std::time::Duration) {
        if self
            .cast_timer
            .arm_timerfd_only(&self.loop_handle, interval)
        {
            return;
        }
        // No timerfd. Fall back on asking for a frame the way this used to,
        // which is the panel's rate rather than the share's and so costs more
        // than it should — but a share that stutters is worse than one that is
        // expensive, and this is the branch that has no timer at all.
        self.needs_render = true;
        self.arm_frame_clock();
    }

    /// The screen-share clock's tick: draw whatever a share is served from.
    pub(super) fn cast_tick(&mut self) {
        // Left in place, not cleared, so that the render below — which
        // reaches `feed_casts`, which reaches `pace_casts` — anchors the
        // next deadline on this one's instant rather than a fresh period
        // from whenever the render finishes. `set_prev_cast_due` spells out
        // why the stale instant is the anchor and not a hazard.
        self.set_prev_cast_due(self.cast_due);
        if self.casts.is_empty() {
            return;
        }
        self.mark_cast_outputs_dirty();
        self.render_if_needed();
        let _ = self.display_handle.flush_clients();
        // Whatever the render did, the next frame is owed. A pass that was
        // skipped — a flip still in the air, a screen that has gone off — never
        // reached `feed_casts`, and a share whose deadline is only ever set
        // from inside a successful composite is one that stops on the first
        // frame it could not draw.
        self.pace_casts();
    }

    /// Ask for a frame on the outputs a share is actually served from.
    ///
    /// Rather than `needs_render`, which asks for every output on the desk. A
    /// share of one monitor is not a reason to redraw the others, and redrawing
    /// an output is what invites every client on it to paint again — which on
    /// the monitor holding the recorder means the recorder repainting its own
    /// preview, thirty times a second, for a picture nobody is sharing.
    fn mark_cast_outputs_dirty(&mut self) {
        let targets = self.cast_targets_now();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let mut marked = false;
        for output in outputs {
            if !self.cast_served_by(&output, &targets) {
                continue;
            }
            // A nested or headless session has no crtcs to name, and redraws
            // from its own timer; `render_if_needed` takes what it needs from
            // the same shared description either way.
            let Some(id) = self.udev.as_ref().and_then(|udev| udev.id_of(&output)) else {
                continue;
            };
            self.dirty_outputs.insert(id);
            marked = true;
        }
        // No output could be named — nested, headless, or a share whose source
        // has gone. Ask the blunt way rather than not at all.
        if !marked {
            self.needs_render = true;
        }
    }

    /// Whether this output can be served to a share right now.
    ///
    /// The sink test comes first: a mirror sink is unmapped, so it is not in
    /// the space, and the checks below would refuse it anyway — but the sink
    /// is also the case `render_output_into` silently redirects to its source,
    /// so naming it keeps a sink from being served under its own identity.
    fn cast_output_servable(&self, output: &Output) -> bool {
        !self.output_mirrors.contains_key(&output.name())
            && self.space.outputs().any(|other| other == output)
            && self.output_powered(output)
            && self.output_is_enabled(output)
    }

    /// Whether `output` is the screen any of these shares is served from.
    ///
    /// The same three answers the deliveries in `feed_casts_from` give
    /// themselves, asked up front: a share of one output is that output's
    /// work, a share of the whole desk belongs to whichever output
    /// `desk_capture_output` nominates, and a share of a window belongs to the
    /// output `window_cast_served_by` nominates, so that a window straddling
    /// two screens is composited once and not twice.
    fn cast_served_by(
        &self,
        output: &Output,
        targets: &[Option<crate::screencast::Target>],
    ) -> bool {
        use crate::screencast::Target;
        let desk_is_ours = self.desk_capture_output().as_ref() == Some(output);
        // A mirror sink is unmapped, so no pass for it ever runs; and a
        // powered-off or disabled screen in the space is skipped before its
        // pass. Either way it serves nothing, and `feed_casts` asking again
        // for the sink's source frame under the sink's identity is how a
        // share got the source's picture at the sink's size.
        if !self.cast_output_servable(output) {
            return false;
        }
        targets.iter().any(|target| match target {
            Some(Target::Output(shared)) => shared == output,
            Some(Target::AllOutputs) => desk_is_ours,
            Some(Target::Window(id)) => self
                .views
                .get(*id)
                .and_then(|view| self.space.element_geometry(&view.window))
                .is_some_and(|geometry| self.window_cast_served_by(geometry, output)),
            // A share that names nothing right now — a followed window that
            // has lost focus — is nobody's work, and leaving the last frame up
            // is what `resolve_cast` already decided on.
            None => false,
        })
    }

    /// Hand this output's frame to anything sharing it.
    pub fn feed_casts<R, B>(&mut self, output: &Output, renderer: &mut R)
    where
        R: Renderer
            + Bind<B>
            + Bind<smithay::backend::allocator::dmabuf::Dmabuf>
            + Offscreen<B>
            + ExportMem
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::ImportDma
            + crate::background_effect::BackgroundEffectRenderer,
        // Held between frames; see `capture_scratch`.
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        if self.casts.is_empty() {
            return;
        }

        // What each share names right now. Resolved once and reused, because a
        // following source is answered from focus and the answer must not
        // change between deciding to composite and deciding who receives it —
        // that is a frame handed to the wrong stream at the wrong size.
        let targets = self.cast_targets_now();

        // Whether this screen is the one a share that is due is served from.
        //
        // Asked of every output's render pass, and the answer used to be the
        // same on all of them: the gate was "does any share want a frame",
        // with nothing about *which screen* the share was of. Every pass that
        // answered yes then asked for a frame of the whole desk, so recording
        // one monitor redrew the others too — and redrawing an output is what
        // invites every client on it to paint again, which for the monitor
        // holding the recorder means the recorder repainting its own preview
        // thirty times a second for a picture nobody was sharing.
        //
        // The work below already knew which output served which share, one
        // predicate at a time; this is the same three predicates asked before
        // the work rather than inside it.
        let serves = self
            .casts
            .iter()
            .any(|cast| cast.stream.wants_frame(Self::CAST_RATE))
            && self.cast_served_by(output, &targets);
        if serves {
            self.feed_casts_from(output, renderer, &targets);
        }

        // Keep drawing while anything is watching — on the share's own clock.
        //
        // Rendering is driven by damage, and a desktop nobody is touching
        // produces none — so the compositor drew one frame, handed it over,
        // and stopped. A share is a stream: the viewer needs a frame whether
        // or not this end has changed, and one that stops arriving reads as a
        // frozen screen rather than a still one.
        self.pace_casts();
    }

    /// The frames a share is fed, once it is known this output serves one.
    ///
    /// Split out of [`Self::feed_casts`] so that the question "is this screen
    /// anybody's business" is asked once and answered before any of this runs,
    /// rather than being re-derived inside each of the four deliveries below.
    ///
    /// The shared-memory deliveries write each frame out of the readback
    /// mapping itself: the pixels are handed to a sink while the mapping is
    /// alive, so a consumer gets them in one copy rather than a copy into an
    /// intermediate `Vec` and then another into its destination.
    fn feed_casts_from<R, B>(
        &mut self,
        output: &Output,
        renderer: &mut R,
        targets: &[Option<crate::screencast::Target>],
    ) where
        R: Renderer
            + Bind<B>
            + Bind<smithay::backend::allocator::dmabuf::Dmabuf>
            + Offscreen<B>
            + ExportMem
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::ImportDma
            + crate::background_effect::BackgroundEffectRenderer,
        // Held between frames; see `capture_scratch`.
        B: 'static,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        // The streams that take a buffer the GPU drew into, first and one at a
        // time. Each is composited straight into the memory the consumer will
        // read, so there is nothing to share between them and nothing to copy.
        self.draw_into_casts(output, renderer, targets);

        // Then the ones that need pixels in shared memory. One composite and
        // one readback serves every client watching this output.
        //
        // What each of the three deliveries would be fed is worked out while
        // `self.casts` is still in the state; the casts then come out for the
        // readbacks, because one of those borrows the whole compositor and the
        // streams are part of it. That is also what lets a mapped frame go
        // straight into a consumer instead of first into a `Vec`.
        let watching_output = self.casts.iter().zip(targets.iter()).any(|(cast, target)| {
            cast.stream.wants_frame(Self::CAST_RATE)
                && !cast.stream.uses_dmabuf()
                && matches!(target, Some(crate::screencast::Target::Output(o)) if o == output)
        });
        let watching_desk = self.casts.iter().zip(targets.iter()).any(|(cast, target)| {
            cast.stream.wants_frame(Self::CAST_RATE)
                && !cast.stream.uses_dmabuf()
                && matches!(target, Some(crate::screencast::Target::AllOutputs))
        }) && self.desk_capture_output().as_ref() == Some(output);

        // Then windows, one composite each. A window is shared as itself
        // rather than as the part of the screen it covers: whatever is on top
        // of it belongs to the desktop, not to the thing being shared.
        //
        // Each window once, however many streams are watching it: a share
        // that follows the focused window and a share of that same window by
        // name both resolve here, and compositing it twice would cost a whole
        // window per extra viewer for an identical picture.
        let mut windows: Vec<u32> = self
            .casts
            .iter()
            .zip(targets.iter())
            .filter(|(cast, _)| {
                cast.stream.wants_frame(Self::CAST_RATE) && !cast.stream.uses_dmabuf()
            })
            .filter_map(|(_, target)| match target {
                Some(crate::screencast::Target::Window(id)) => Some(*id),
                _ => None,
            })
            .collect();
        windows.sort_unstable();
        windows.dedup();

        // Both taken out for the duration, the same way `draw_into_casts`
        // takes them: the reads below borrow the whole state, and the streams
        // being fed are part of it.
        let mut casts = std::mem::take(&mut self.casts);
        let pipewire = self.pipewire.take();

        if watching_output {
            if let Some(size) = output
                .current_mode()
                .map(|mode| output.current_transform().transform_size(mode.size))
            {
                let region = smithay::utils::Rectangle::from_size((size.w, size.h).into());
                // The cursor is drawn in: this is a picture of a screen rather
                // than a screenshot of one, and a share without a pointer is
                // hard to follow.
                let result = self.read_output_pixels_with::<R, B, _>(
                    output,
                    region,
                    true,
                    renderer,
                    |pixels, size| {
                        Self::push_to_casts(
                            &mut casts,
                            pipewire.as_ref(),
                            targets,
                            |target| {
                                matches!(target, crate::screencast::Target::Output(o) if o == output)
                            },
                            pixels,
                            size,
                        );
                        Ok(())
                    },
                );
                if let Err(e) = result {
                    tracing::warn!("could not read a frame for a screencast: {e}");
                }
            }
        }

        // Then the whole desk, if anything is watching it — once per frame
        // rather than once per monitor, on whichever output does the work.
        if watching_desk {
            let result = self.read_desk_pixels::<R, B, _>(renderer, |pixels, size| {
                Self::push_to_casts(
                    &mut casts,
                    pipewire.as_ref(),
                    targets,
                    |target| matches!(target, crate::screencast::Target::AllOutputs),
                    pixels,
                    size,
                );
                Ok(())
            });
            if let Err(e) = result {
                tracing::warn!("could not read the desk for a screencast: {e}");
            }
        }

        for id in windows {
            // Only from the one output that serves it, so a window straddling
            // two screens is composited once per period and not once for each.
            let on_this_output = self
                .views
                .get(id)
                .and_then(|view| self.space.element_geometry(&view.window))
                .is_some_and(|geometry| self.window_cast_served_by(geometry, output));
            if !on_this_output {
                continue;
            }
            let result = self.read_window_pixels::<R, B, _>(id, renderer, |pixels, size| {
                Self::push_to_casts(
                    &mut casts,
                    pipewire.as_ref(),
                    targets,
                    |target| {
                        matches!(target, crate::screencast::Target::Window(other) if *other == id)
                    },
                    pixels,
                    size,
                );
                Ok(())
            });
            if let Err(e) = result {
                tracing::warn!("could not read a window for a screencast: {e}");
            }
        }

        self.pipewire = pipewire;
        self.casts = casts;
    }

    /// What a source names right now.
    ///
    /// `None` is "nothing to point at just now" rather than an error: a share
    /// following the focused window has nothing to show while focus is
    /// nowhere, and the honest thing to do is leave the last frame up until
    /// there is a window again. Tearing the share down would mean a click on
    /// the desktop ended the meeting.
    fn resolve_cast(
        &self,
        source: &crate::screencast::Source,
    ) -> Option<crate::screencast::Target> {
        use crate::screencast::{Source, Target};
        match source {
            Source::Output(output) => self
                .cast_output_servable(output)
                .then(|| Target::Output(output.clone())),
            Source::Window(id) => self
                .views
                .get(*id)
                .filter(|view| view.mapped && !view.minimized && view.visible)
                .map(|view| Target::Window(view.id)),
            Source::AllOutputs => self.desk_capture_output().map(|_| Target::AllOutputs),
            Source::FollowOutput => self
                .active_output
                .as_ref()
                .and_then(|name| self.output_by_name(name))
                .filter(|output| self.cast_output_servable(output))
                .map(Target::Output),
            Source::FollowWindow => self
                .views
                .get(self.focused)
                .filter(|view| view.mapped && !view.minimized && view.visible)
                .map(|view| Target::Window(view.id)),
        }
    }

    /// Where on the desk a point inside one of this session's streams lands.
    ///
    /// The only coordinate space a remote application has. It is looking at a
    /// picture — of a monitor, of a window, of the whole desk — and it clicks
    /// on what it sees, so what reaches the portal is a position inside that
    /// picture and a node number saying which picture. Turning that back into
    /// a place on the desk is this end's job, and nothing else can do it: the
    /// application has never been told where the window is, and it must not be.
    ///
    /// Mapped proportionally rather than by adding an origin and dividing by a
    /// scale. The two are the same for the ordinary case and only the
    /// proportional one survives the others: a rotated monitor streams at its
    /// transformed size, a HiDPI one streams at more pixels than it occupies
    /// in the layout, and a share of the whole desk streams at the largest
    /// scale of any monitor on it (see `all_outputs_layout`). One ratio covers
    /// all three, and the alternative is three special cases that each go
    /// wrong on somebody's desk.
    ///
    /// `None` when the node names no stream this compositor handed out, or
    /// when what it was following has gone — a share of the focused window
    /// with focus nowhere. Dropping the event is the right answer to both:
    /// guessing at a position would click on whatever happened to be under it.
    ///
    /// `None` while locked as well. The lock gate in `handle_screencast`
    /// drops pointer and touch motion before it gets here, but relative
    /// motion never comes through this function — sweeps are refused at the
    /// dispatcher — so a position that resolves here would land on the lock
    /// screen if any caller reached it without that gate. Refusing here
    /// keeps the mapping itself unable to name a locked point.
    pub fn remote_point(&self, node: u32, x: f64, y: f64) -> Option<Point<f64, Logical>> {
        if self.locked {
            return None;
        }
        // A remote application is free to send any double. One that is not a
        // number would reach the seat as the pointer's location and stay
        // there — every later motion is computed from it — so it is dropped
        // here as well as at the bus boundary.
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let cast = self
            .casts
            .iter()
            .find(|cast| cast.stream.node_id() == node)?;
        let target = self.resolve_cast(&cast.source)?;
        let rect = self.target_rect(&target)?;
        let size = self.target_size(&target)?;
        if size.w <= 0 || size.h <= 0 {
            return None;
        }
        let inside: Point<f64, Logical> = (
            x * rect.size.w as f64 / size.w as f64,
            y * rect.size.h as f64 / size.h as f64,
        )
            .into();
        Some(rect.loc.to_f64() + inside)
    }

    /// Where a captured thing sits in the layout, in the layout's own units.
    ///
    /// The companion to `target_size`, which answers the same question in the
    /// pixels the stream carries. Both are needed together and only together:
    /// one says how big the picture is and the other says what part of the
    /// desk it is a picture of.
    fn target_rect(&self, target: &crate::screencast::Target) -> Option<Rectangle<i32, Logical>> {
        match target {
            crate::screencast::Target::Output(output) if self.cast_output_servable(output) => {
                self.space.output_geometry(output)
            }
            crate::screencast::Target::Output(_) => None,
            crate::screencast::Target::Window(id) => self.window_capture_geometry(*id),
            crate::screencast::Target::AllOutputs => {
                self.all_outputs_layout().map(|(union, _)| union)
            }
        }
    }

    /// What to call a stream, which is what a consumer shows in its own list.
    ///
    /// From the source rather than from what it currently resolves to: the name
    /// is fixed at negotiation and a following share that renamed itself every
    /// time focus moved would be a recorder whose file name is whatever window
    /// was in front when it stopped.
    fn cast_name(
        &self,
        source: &crate::screencast::Source,
        target: &crate::screencast::Target,
    ) -> String {
        use crate::screencast::{Source, Target};
        match (source, target) {
            (Source::AllOutputs, _) => "all monitors".to_owned(),
            (Source::FollowOutput, _) => "the active monitor".to_owned(),
            (Source::FollowWindow, _) => "the focused window".to_owned(),
            (_, Target::Output(output)) => output.name(),
            (_, Target::Window(id)) => self
                .views
                .get(*id)
                .map(|view| view.title())
                .unwrap_or_else(|| "a window".to_owned()),
            (_, Target::AllOutputs) => "all monitors".to_owned(),
        }
    }

    /// The size a source is now, whatever it was when the share started.
    fn cast_size(
        &self,
        source: &crate::screencast::Source,
    ) -> Option<smithay::utils::Size<i32, smithay::utils::Physical>> {
        self.target_size(&self.resolve_cast(source)?)
    }

    /// How big a picture of this would be.
    fn target_size(
        &self,
        target: &crate::screencast::Target,
    ) -> Option<smithay::utils::Size<i32, smithay::utils::Physical>> {
        match target {
            crate::screencast::Target::Output(output) if self.cast_output_servable(output) => {
                output
                    .current_mode()
                    .map(|mode| output.current_transform().transform_size(mode.size))
            }
            crate::screencast::Target::Output(_) => None,
            crate::screencast::Target::Window(id) => {
                let geometry = self.window_capture_geometry(*id)?;
                Some((geometry.size.w.max(1), geometry.size.h.max(1)).into())
            }
            crate::screencast::Target::AllOutputs => self.desk_size(),
        }
    }

    /// How big a picture of the whole desk is.
    ///
    /// At least one pixel each way: an empty layout would otherwise negotiate
    /// a zero-sized stream, which PipeWire accepts and no consumer can read.
    pub(super) fn desk_size(&self) -> Option<smithay::utils::Size<i32, smithay::utils::Physical>> {
        let (union, scale) = self.all_outputs_layout()?;
        let size = union.size.to_f64().to_physical(scale);
        // The two dimensions are multiplied together as `stride * height`
        // when a frame is allocated, so a scale far outside anything a
        // monitor can carry must not be saturated into an impossible frame:
        // it is refused while it is still a real number.
        let pixels = size.w * size.h;
        if !size.w.is_finite()
            || !size.h.is_finite()
            || pixels < 1.0
            || pixels > f64::from(i32::MAX)
        {
            tracing::warn!(
                "screencast: refusing a desk of {}x{} pixels",
                size.w,
                size.h
            );
            return None;
        }
        let size: smithay::utils::Size<i32, smithay::utils::Physical> = size.to_i32_round();
        Some((size.w.max(1), size.h.max(1)).into())
    }

    /// The rectangle every monitor sits inside, and the scale to draw it at.
    ///
    /// The largest scale of any of them, not the smallest and not one: the
    /// point of sharing the whole desk is that somebody watching can read what
    /// is on it, and a two-monitor desk where one screen is HiDPI would
    /// otherwise be captured with that screen halved. Oversampling the coarser
    /// monitor costs pixels; undersampling the finer one costs the text.
    pub(super) fn all_outputs_layout(&self) -> Option<(Rectangle<i32, Logical>, f64)> {
        let mut union: Option<Rectangle<i32, Logical>> = None;
        let mut scale: f64 = 1.0;
        for output in self.space.outputs() {
            let Some(geometry) = self.space.output_geometry(output) else {
                continue;
            };
            scale = scale.max(output.current_scale().fractional_scale());
            union = Some(match union {
                Some(union) => union.merge(geometry),
                None => geometry,
            });
        }
        union.map(|union| (union, scale))
    }

    /// Which output does the work for a share of the whole desk.
    ///
    /// Every output's frame calls into the capture path, and a picture of the
    /// desk is the same picture whichever of them asked for it — so it is
    /// composited on one of their frames and skipped on the rest. Without this
    /// a three-monitor desk composited the whole layout three times a frame.
    ///
    /// The first powered, enabled, non-sink in the space's order, which is
    /// stable for as long as the set of monitors is: any one of them would do,
    /// and one that moved would mean a frame missed or drawn twice each time
    /// it changed. A powered-off first screen would never draw the desk, and
    /// a mirror sink is unmapped, so neither is nominated — a desk whose
    /// every screen is off has no nominator, and the share dims rather than
    /// compositing a frame nobody's pass will carry.
    fn desk_capture_output(&self) -> Option<Output> {
        self.space
            .outputs()
            .find(|output| self.cast_output_servable(output))
            .cloned()
    }

    /// Whether `output` is the one that serves a window's casts.
    ///
    /// A window straddling two screens is on both, and every output's frame
    /// walks the casts — so an overlap test alone composited it once per
    /// screen it touched, twice the work for one picture. The rule here is
    /// one serving output per window, the one it overlaps most, with the
    /// space's order breaking ties; the same answer on both paths that ask
    /// (the shared-memory loop and the DMA-BUF arm), which is what makes the
    /// two agree that a window is drawn once per period.
    fn window_cast_served_by(&self, geometry: Rectangle<i32, Logical>, output: &Output) -> bool {
        let names = self
            .space
            .outputs()
            .map(|other| (other.name(), self.space.output_geometry(other)));
        serving_cast_output(names, geometry).is_some_and(|name| name == output.name())
    }

    /// Agree a new format for anything whose source has resized.
    ///
    /// Called from the backend before it feeds them, because only the backend
    /// can allocate: `allocate` is handed the new size and answers with the
    /// buffers the stream will hand out, or with none — which is right for a
    /// nested session, whose streams are shared memory anyway and whose memory
    /// is allocated when PipeWire asks rather than up front.
    ///
    /// A closure rather than the renderer, because the renderer is generic in
    /// the render pass and only one of the two can allocate at all. See
    /// `Captures::cast_targets`.
    pub fn resize_casts<F>(&mut self, mut allocate: F)
    where
        F: FnMut(
            smithay::utils::Size<i32, smithay::utils::Physical>,
        ) -> Vec<smithay::backend::allocator::dmabuf::Dmabuf>,
    {
        let resized: Vec<(usize, smithay::utils::Size<i32, smithay::utils::Physical>)> = self
            .casts
            .iter()
            .enumerate()
            .filter_map(|(at, cast)| {
                let size = self.cast_size(&cast.source)?;
                cast.stream.needs_renegotiation(size).then_some((at, size))
            })
            .collect();
        if resized.is_empty() {
            return;
        }

        for (at, size) in resized {
            // Buffers of the new size, before the offer goes out: the consumer
            // may take the format at once and ask for them on its own thread.
            let targets = allocate(size);
            let mut casts = std::mem::take(&mut self.casts);
            if let (Some(cast), Some(pipewire)) = (casts.get_mut(at), self.pipewire.as_ref()) {
                if let Err(e) = cast
                    .stream
                    .renegotiate(size, targets, &pipewire.thread_loop)
                {
                    tracing::warn!("could not resize a screencast: {e}");
                }
            }
            self.casts = casts;
        }
    }

    /// Composite a frame straight into the buffer each waiting stream will
    /// hand to its consumer.
    ///
    /// The point of the whole DMA-BUF path: the shared-memory one reads a
    /// screen back off the GPU and writes it out again — fifteen megabytes a
    /// frame at 1440p, thirty times a second — and this one draws where the
    /// consumer is already looking.
    fn draw_into_casts<R>(
        &mut self,
        output: &Output,
        renderer: &mut R,
        targets: &[Option<crate::screencast::Target>],
    ) where
        R: Renderer
            + Bind<smithay::backend::allocator::dmabuf::Dmabuf>
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::ImportDma
            + crate::background_effect::BackgroundEffectRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        // What each share names was resolved by the caller and handed in, so
        // the answer is the same one the delivery below uses; resolving it
        // again here is how a frame goes to the wrong stream at the wrong
        // size. Whether a share of the whole desk is this output's job is
        // worked out for the same reason.
        let desk_is_ours = self.desk_capture_output().as_ref() == Some(output);

        // Both taken out for the duration: compositing needs the whole state,
        // and the stream being drawn into is part of it.
        // What each frame says about itself. Nothing, today: every composite
        // below draws the whole picture into a buffer it has not drawn into
        // before, so there is no part of it that is *not* new and no region
        // that could be named honestly. A stream told nothing sends the whole
        // frame as its damage — the reading that repaints everything — which is
        // what a consumer does with a frame it was told nothing about anyway.
        // See `screencast::stream::write_damage`.
        let damaged: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>] = &[];
        let mut casts = std::mem::take(&mut self.casts);
        let pipewire = self.pipewire.take();
        if let Some(pipewire) = pipewire.as_ref() {
            for (cast, target) in casts.iter_mut().zip(targets.iter()) {
                if !cast.stream.uses_dmabuf() || !cast.stream.wants_frame(Self::CAST_RATE) {
                    continue;
                }
                match target {
                    Some(crate::screencast::Target::Output(shared)) if shared == output => {
                        let shared = shared.clone();
                        let size = match shared.current_mode() {
                            Some(mode) => shared.current_transform().transform_size(mode.size),
                            None => continue,
                        };
                        cast.stream
                            .with_target(size, damaged, &pipewire.thread_loop, |target| {
                                // The cursor is drawn in: this is a picture of
                                // a screen rather than a screenshot of one, and
                                // a share without a pointer is hard to follow.
                                self.render_output_into(&shared, target.clone(), true, renderer)
                                    .map_err(|e| e.to_string())
                            });
                    }
                    Some(crate::screencast::Target::Window(id)) => {
                        let id = *id;
                        // Only from the output that serves it — the one it
                        // overlaps most — so a window straddling two screens is
                        // composited once for the period, not once for each.
                        let geometry = self
                            .views
                            .get(id)
                            .and_then(|view| self.space.element_geometry(&view.window));
                        let on_this_output = geometry
                            .is_some_and(|geometry| self.window_cast_served_by(geometry, output));
                        let Some(geometry) =
                            geometry.filter(|g| on_this_output && g.size.w > 0 && g.size.h > 0)
                        else {
                            continue;
                        };
                        let size = (geometry.size.w, geometry.size.h).into();
                        cast.stream
                            .with_target(size, damaged, &pipewire.thread_loop, |target| {
                                self.render_window_into(id, target.clone(), renderer)
                                    .map_err(|e| e.to_string())
                            });
                    }
                    // One monitor's frame does the desk, and the rest skip it:
                    // the picture is the same whichever of them asked.
                    Some(crate::screencast::Target::AllOutputs) if desk_is_ours => {
                        let Some(size) = self.desk_size() else {
                            continue;
                        };
                        cast.stream
                            .with_target(size, damaged, &pipewire.thread_loop, |target| {
                                self.render_desk_into(target.clone(), renderer)
                                    .map_err(|e| e.to_string())
                            });
                    }
                    _ => {}
                }
            }
        }
        self.pipewire = pipewire;
        self.casts = casts;
    }

    /// What every running share names right now, in `self.casts` order.
    ///
    /// Kept alongside the casts rather than inside them: a following source is
    /// answered from the compositor's state, and storing the answer would mean
    /// deciding when to refresh it. This way there is nothing to keep in step.
    fn cast_targets_now(&self) -> Vec<Option<crate::screencast::Target>> {
        self.casts
            .iter()
            .map(|cast| self.resolve_cast(&cast.source))
            .collect()
    }

    /// Hand a frame to every cast a predicate matches.
    ///
    /// Matched on what each share resolves to rather than on what it asked
    /// for, so a stream following the focused window is fed by the same
    /// composite that feeds a stream naming that window outright. `targets`
    /// runs alongside `self.casts`; a share that resolves to nothing is fed
    /// nothing.
    ///
    /// The casts and the PipeWire connection are taken out of the state by the
    /// caller rather than reached through `self`: the frame arrives from
    /// inside a readback's sink, which borrows the compositor for the
    /// duration.
    fn push_to_casts(
        casts: &mut [crate::screencast::Cast],
        pipewire: Option<&crate::screencast::stream::Pipewire>,
        targets: &[Option<crate::screencast::Target>],
        matches: impl Fn(&crate::screencast::Target) -> bool,
        pixels: &[u8],
        size: smithay::utils::Size<i32, smithay::utils::Physical>,
    ) {
        let Some(pipewire) = pipewire else {
            return;
        };
        for (cast, target) in casts.iter_mut().zip(targets.iter()) {
            let feed = !cast.stream.uses_dmabuf() && target.as_ref().is_some_and(&matches);
            if feed {
                // Every pixel of this frame is new: the readback composited the
                // whole region into a buffer that held something else before
                // it, and there is no smaller set of rectangles that would be
                // true. An empty hint is the whole frame — see `draw_into_casts`.
                cast.stream.push(pixels, size, &[], &pipewire.thread_loop);
            }
        }
    }

    /// Whether a view is showing on this output at all.
    ///
    /// Overlap, not containment: a window straddling two screens is on both,
    /// and the caller picks one. False for a view that has gone — which is how
    /// a capture of a closed window stops being anybody's to serve.
    pub fn window_is_on(&self, id: u32, output: &Output) -> bool {
        self.views
            .get(id)
            .and_then(|view| self.space.element_geometry(&view.window))
            .zip(self.space.output_geometry(output))
            .map(|(window, screen)| screen.overlaps(window))
            .unwrap_or(false)
    }

    /// Whether `injection` only lifts something a remote end had pressed.
    ///
    /// The one kind of remote input a lock may still admit. A button-up, a
    /// key-up, or a touch-up cannot put anything into the lock screen — it
    /// can only stop a control staying down — so admitting it while locked
    /// costs nothing and refusing it wedges the control until unlock.
    /// Pointer motion, presses, axes, and touch-downs/motions do not
    /// qualify: each of them moves or presses on the lock screen.
    fn injection_is_release(injection: crate::screencast::remote::Injection) -> bool {
        use crate::screencast::remote::Injection;
        matches!(
            injection,
            Injection::PointerButton { pressed: false, .. }
                | Injection::KeyboardKeycode { pressed: false, .. }
                | Injection::KeyboardKeysym { pressed: false, .. }
                | Injection::TouchUp { .. }
        )
    }

    /// Carry out what the portal asked for.
    pub fn handle_screencast(&mut self, message: crate::screencast::portal::Message) {
        use crate::screencast::portal::Message;

        match message {
            Message::Start {
                types,
                restore,
                reply,
            } => self.open_screencast_picker(types, restore, reply),
            Message::StartRemote {
                devices,
                types,
                reply,
            } => self.open_remote_picker(devices, types, reply),
            Message::Inject(injection) => {
                if !self.locked {
                    self.inject_remote(injection);
                } else if Self::injection_is_release(injection) {
                    // A release that arrives while locked is still let
                    // through: it can only lift a button, key, or touch the
                    // remote end pressed before the lock. Dropping it would
                    // wedge that control down for the whole lock, which the
                    // next unlock would hand straight back to the desktop.
                    self.inject_remote(injection);
                }
            }
            // The reading half of the socket ConnectToEIS answered with. The
            // bus thread made the pair and checked the grant; this end builds
            // the EI context, because the context is read by a calloop source
            // and calloop is here. See [`crate::libei`].
            Message::ConnectEis {
                session,
                stream,
                devices,
            } => self.connect_eis(session, stream, devices),
            Message::RevokeEis { session } => self.revoke_eis(&session),
            Message::StartInputCapture {
                app_id,
                capabilities,
                reply,
            } => self.open_input_capture_picker(app_id, capabilities, reply),
            Message::ConnectInputCaptureEis {
                session,
                generation,
                stream,
                capabilities,
            } => self.connect_input_capture_eis(session, generation, stream, capabilities),
            Message::DisableInputCapture {
                session,
                generation,
            } => self.disable_input_capture(&session, generation),
            Message::ReleaseInputCapture {
                session,
                generation,
                activation_id,
            } => self.release_input_capture(&session, generation, activation_id),
            Message::RevokeInputCapture {
                session,
                generation,
            } => self.revoke_input_capture(&session, generation, true),
            Message::Close { node } => self.stop_cast(node),
            Message::ClipboardRead { reply } => {
                // Nothing of the desktop crosses a lock. A remote session is
                // suspended by the lock (`lock_with_shell`), but its bus
                // connection is not — and this answer is the desk's clipboard:
                // a password copied seconds before locking is exactly what a
                // paste from the history would serve it.
                if self.locked {
                    let _ = reply.try_send(None);
                    return;
                }
                // The compositor's own selection first — a paste out of the
                // history — then the newest entry, which is what a client's
                // copy recorded. Both are text; an image or a file list has
                // nowhere to be read back from here.
                let text = self.clipboard.paste_text();
                let _ = reply.try_send(text);
            }
            Message::ClipboardSet { text } => {
                // Refused, not queued: a clipboard that changes while the
                // user is away is a clipboard that changed behind their
                // back, and the remote end learns of it at the next paste.
                if self.locked {
                    return;
                }
                // Only a copy the history actually kept has anything behind
                // an offer. With the history off, or for whitespace, `record`
                // keeps nothing — taking the selection for that would leave
                // every local paste afterwards answering nothing (or an older
                // entry), and this end is the only owner the remote copy
                // could have had.
                if !self.clipboard.record(text) {
                    return;
                }
                self.notify_clipboard();
                // The compositor takes the selection so a local client can
                // paste what the remote copied. The application that copied it
                // is not on this machine, so the history is the only owner.
                self.offer_clipboard();
            }
        }
    }

    /// Carry out a screenshot portal request.
    pub fn handle_screenshot(&mut self, message: crate::screenshot::Message) {
        use crate::screenshot::Message;

        match message {
            Message::Capture {
                interactive: _,
                modal: _,
                reply,
            } => {
                // A locked session serves no screenshot: the pixels on screen
                // are the lock screen's, and a picture of what a share of the
                // desk would carry is exactly what the lock exists to keep
                // off the wire. Every picker path below refuses the same way.
                if self.locked {
                    let _ = reply.try_send(Err("the session is locked".to_owned()));
                    return;
                }
                // Bounded before queued, not after — the same discipline the
                // screencopy and image-capture doors keep. Every entry on this
                // vector is a whole-screen read-back in a later frame, so a
                // caller asking in a loop would otherwise leave the pass
                // serving a backlog nobody will look at, and the applications
                // behind it waiting on calls that are never answered. A
                // request past the cap is told now.
                let queued = self.pending_screenshots.len();
                if queued >= crate::screenshot::MAX_PENDING_SCREENSHOTS {
                    tracing::debug!(
                        "{queued} portal screenshot requests already queued; refusing another"
                    );
                    let _ = reply.try_send(Err(format!(
                        "the compositor is already holding {queued} unanswered screenshots"
                    )));
                    return;
                }
                let output = self
                    .active_output
                    .as_deref()
                    .and_then(|name| self.space.outputs().find(|o| o.name() == name))
                    .cloned()
                    .or_else(|| self.space.outputs().next().cloned());
                self.pending_screenshots
                    .push(crate::screenshot::PendingScreenshot {
                        output,
                        window_id: None,
                        reply,
                        queued_at: std::time::Instant::now(),
                    });
                // An idle desktop draws nothing, and a screenshot of an idle
                // desktop is the ordinary case. Without a frame there is no
                // `service_screencopy` pass to serve the request on.
                self.needs_render = true;
            }
        }
    }

    /// How long a chooser stays up before it gives up on being answered.
    ///
    /// The application is waiting on this: its own dialogue says the share is
    /// starting for as long as the chooser is open, so a user who walked away
    /// leaves it there. Long enough to read the list and think about it.
    const PICK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    fn open_input_capture_picker(
        &mut self,
        app_id: String,
        capabilities: u32,
        reply: async_channel::Sender<Result<u32, String>>,
    ) {
        // A locked session is not asking anybody whether to open a portal:
        // the only thing on screen is the lock screen, and a chooser drawn
        // under it would take the password meant for it.
        if self.locked {
            let _ = reply.try_send(Err("the session is locked".to_owned()));
            return;
        }
        if self.picker.is_some() {
            let _ = reply.try_send(Err("something else is already being chosen".to_owned()));
            return;
        }
        // Input capture is never covered by the unsafe screen-share escape
        // hatch. With no trusted shell there is nobody who can grant it.
        if !self.shell_can_draw() {
            let _ = reply.try_send(Err("no consent UI is available".to_owned()));
            return;
        }
        self.raise_picker(
            Vec::new(),
            capabilities,
            Vec::new(),
            app_id,
            crate::screencast::Reply::InputCapture(reply),
        );
    }

    /// Ask the user what to share.
    fn open_screencast_picker(
        &mut self,
        types: u32,
        restore: Option<crate::screencast::Remembered>,
        reply: async_channel::Sender<Result<crate::screencast::portal::Started, String>>,
    ) {
        // A locked session answers no portal questions, remembered source or
        // not: sharing the screen behind a lock screen is exactly what the
        // lock is for, and a chooser would eat the password on top of it.
        if self.locked {
            let _ = reply.try_send(Err("the session is locked".to_owned()));
            return;
        }
        // One at a time. Two choosers on screen with one keyboard between them
        // is a race the user cannot see, let alone win.
        if self.picker.is_some() {
            let _ = reply.try_send(Err("something else is already being chosen".to_owned()));
            return;
        }

        // The same thing as last time, if the application asked for that and
        // the thing is still there. Before the chooser rather than as a row in
        // it: the point of a remembered share is that a recorder set up in
        // March still records the right screen in June without anybody at the
        // keyboard, and a chooser that has to be answered is exactly what the
        // application asked to avoid.
        if let Some(remembered) = restore {
            match self.restore_source(&remembered, types) {
                Some(source) => {
                    // The remembered form rather than the source: an `Output`
                    // prints its every mode and instance, and a line nobody
                    // can read in a log is a line that is not there.
                    tracing::info!("sharing {remembered:?} again, as the application asked");
                    self.begin_cast(source, 0, crate::screencast::Reply::Cast(reply));
                    return;
                }
                // Not a failure. The monitor is unplugged or the window is
                // closed, and the honest answer is the chooser — sharing some
                // other screen because it is the one left would hand over a
                // desk nobody agreed to.
                None => tracing::info!(
                    "the application asked to share {remembered:?} again, \
                     which is not here, so asking"
                ),
            }
        }

        let sources = self.screencast_sources(types);
        if sources.is_empty() {
            let _ = reply.try_send(Err("there is nothing to share".to_owned()));
            return;
        }

        // No trusted UI means no consent. Sharing a fallback source here used
        // to expose the desktop after a shell crash or during startup.
        //
        // `VIEWPORT_UNSAFE_NO_CONSENT=1` is a debug-build-only test escape
        // hatch (see `no_consent_allowed`): a release build refuses it and
        // logs the refusal, so an inherited environment variable cannot turn
        // a missing shell into an unconsented screen share.
        if !self.shell_can_draw() {
            if no_consent_allowed(
                std::env::var_os("VIEWPORT_UNSAFE_NO_CONSENT"),
                cfg!(debug_assertions),
            ) {
                let source = sources.into_iter().next().expect("checked above");
                tracing::warn!(
                    "VIEWPORT_UNSAFE_NO_CONSENT=1: sharing {} without asking (debug build)",
                    source.describe()
                );
                self.begin_cast(source, 0, crate::screencast::Reply::Cast(reply));
                return;
            }
            tracing::warn!("refusing screen sharing because no consent UI is available");
            let _ = reply.try_send(Err("no consent UI is available".to_owned()));
            return;
        }

        self.raise_picker(
            sources,
            0,
            Vec::new(),
            String::new(),
            crate::screencast::Reply::Cast(reply),
        );
    }

    /// Put a chooser on screen and hand the keyboard to it.
    ///
    /// Everything the two kinds of chooser have in common, which is all of it
    /// except what is being asked: minting an id so a late answer cannot land
    /// on a later question, taking the keys, telling the shell, and arming the
    /// clock that answers for a user who walked away. Shared rather than
    /// copied because the remote-desktop chooser is the same dialogue with a
    /// different sentence at the top, and a second copy of this would be a
    /// second place for the focus restore or the timeout to be forgotten.
    fn raise_picker(
        &mut self,
        sources: Vec<crate::screencast::Source>,
        devices: u32,
        shortcuts: Vec<crate::shortcuts::Granted>,
        app: String,
        reply: crate::screencast::Reply,
    ) {
        let id = self.next_pick;
        self.next_pick = self.next_pick.wrapping_add(1).max(1);
        self.picker = Some(crate::screencast::Picker {
            id,
            sources,
            selected: 0,
            restore: self.focused,
            devices,
            shortcuts,
            app,
            reply,
            timeout_token: None,
        });

        // The keys have to come here rather than to whatever was focused: the
        // chooser is driven from the compositor, and a keystroke meant for it
        // that reached a terminal instead would be typed into it.
        if let Some(keyboard) = self.seat.get_keyboard() {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            keyboard.set_focus(
                self,
                Option::<crate::keyboard_focus::KeyboardFocus>::None,
                serial,
            );
        }
        self.notify_picker();

        // Answered either way, in the end. An application left waiting on a
        // chooser nobody is looking at shows a share that is forever about to
        // start. If registering the deadline itself fails, cancel immediately
        // so `self.picker` never stays stuck `Some` and wedges keyboard input.
        match self.loop_handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(Self::PICK_TIMEOUT),
            move |_, _, state| {
                if state.picker.as_ref().is_some_and(|picker| picker.id == id) {
                    tracing::info!("nobody answered the chooser");
                    state.cancel_screencast_pick();
                }
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            },
        ) {
            Ok(token) => {
                if let Some(picker) = self.picker.as_mut() {
                    picker.timeout_token = Some(token);
                }
            }
            Err(e) => {
                tracing::warn!("screencast picker: could not arm timeout ({e}); cancelling");
                self.cancel_screencast_pick();
            }
        }
    }

    /// Answer a global-shortcuts request.
    ///
    /// Three ways it can go, and only the middle one puts anything on screen.
    /// Nothing this keymap can match is refused without asking — see
    /// `Granted::from_request`, and note that a partial list is still put to
    /// the person, because what they are agreeing to is what the application
    /// will actually end up holding. A list this application has already
    /// agreed to is granted on the spot; anything else is a dialogue.
    pub fn handle_shortcuts(&mut self, message: crate::shortcuts::Message) {
        match message {
            crate::shortcuts::Message::Bind {
                app_id,
                session,
                shortcuts,
                reply,
            } => {
                // As for the portal choosers: a locked session is not
                // granting new shortcuts to anything, because the chooser
                // that asks about them cannot be shown and a grant that
                // already exists is suspended by the key path anyway.
                if self.locked {
                    let _ = reply.try_send(Err("the session is locked".to_owned()));
                    return;
                }
                let wanted: Vec<crate::shortcuts::Granted> = shortcuts
                    .iter()
                    .filter_map(|request| {
                        let granted = crate::shortcuts::Granted::from_request(request);
                        if granted.is_none() {
                            // Said out loud: from the application's side this
                            // is a shortcut that never fires, and the reason
                            // is a trigger this desktop could not read.
                            tracing::info!(
                                "shortcuts: {app_id:?} asked for {:?} on {:?}, which is not a chord here",
                                request.id,
                                request.trigger
                            );
                        }
                        granted
                    })
                    .collect();

                // A chord already granted to another session is refused, not
                // shared. Two sessions holding the same chord would both be
                // told about one press — or worse, the later grant would
                // silently shadow the first — and the person who agreed to
                // "Discord may hear Mod4+grave" never agreed to a second
                // application hearing it too. The refusal happens before the
                // picker is raised, so nothing is asked about a chord that
                // cannot be given. A session re-binding its own chords is
                // replacing them (see `grant_shortcuts`), so its own rows do
                // not count.
                let (duplicate, surviving): (Vec<_>, Vec<_>) =
                    wanted.into_iter().partition(|shortcut| {
                        self.shortcuts.iter().any(|grant| {
                            grant.session != session
                                && grant.shortcut.keysym == shortcut.keysym
                                && grant.shortcut.modifiers == shortcut.modifiers
                        })
                    });
                for taken in &duplicate {
                    tracing::info!(
                        "shortcuts: {app_id:?} asked for {:?}, which is already granted elsewhere",
                        taken.id
                    );
                }
                let wanted = surviving;
                if wanted.is_empty() {
                    // Either every chord was already taken, or nothing could
                    // be matched at all — the application is told it got
                    // nothing, which is a refusal rather than an empty
                    // success.
                    let _ = reply.try_send(Err("no shortcut here could be matched".to_owned()));
                    return;
                }

                if self.pending_shortcuts.is_some() {
                    // A picker is already up for a shortcuts request. A
                    // second Bind would overwrite `pending_shortcuts`, and
                    // confirming the first dialogue would then grant the
                    // second session's chords under the first's name — or
                    // grant a session that already closed. Refuse outright:
                    // the frontend retries after the dialogue comes down.
                    let _ =
                        reply.try_send(Err("something else is already being chosen".to_owned()));
                    return;
                }

                // Already agreed to, so not asked again. The record is by
                // application and by chord; see `shortcuts::Store`.
                //
                // Checked against what is left after the duplicate filter
                // above: a remembered grant cannot resurrect a chord that
                // another live session already holds, so the remembered-
                // chord fast path goes through the same refusal.
                if self.shortcuts_store.covers(&app_id, &wanted) {
                    tracing::info!(
                        "shortcuts: {app_id:?} keeps {} it was already given",
                        crate::shortcuts::count(wanted.len())
                    );
                    let granted = self.grant_shortcuts(&session, &app_id, &wanted);
                    let _ = reply.try_send(Ok(granted));
                    return;
                }

                if self.picker.is_some() {
                    let _ =
                        reply.try_send(Err("something else is already being chosen".to_owned()));
                    return;
                }
                // The same refusal the remote-desktop path makes, for the same
                // reason: a machine that hands out keys because its own user
                // interface is broken has turned a shell bug into a way in.
                if !self.shell_can_draw() {
                    tracing::warn!(
                        "no desktop page is drawing, so refusing to give an application a global shortcut"
                    );
                    let _ = reply.try_send(Err("there is nobody to ask".to_owned()));
                    return;
                }

                tracing::info!(
                    "{app_id:?} is asking for {}: {}",
                    crate::shortcuts::count(wanted.len()),
                    wanted
                        .iter()
                        .map(|shortcut| shortcut.chord.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                self.pending_shortcuts = Some((session, app_id.clone()));
                self.raise_picker(
                    Vec::new(),
                    0,
                    wanted,
                    app_id,
                    crate::screencast::Reply::Shortcuts(reply),
                );
            }
            crate::shortcuts::Message::List { session, reply } => {
                let held: Vec<crate::shortcuts::Granted> = self
                    .shortcuts
                    .iter()
                    .filter(|grant| grant.session == session)
                    .map(|grant| grant.shortcut.clone())
                    .collect();
                let _ = reply.try_send(Ok(held));
            }
            crate::shortcuts::Message::Close { session } => {
                let before = self.shortcuts.len();
                self.shortcuts.retain(|grant| grant.session != session);
                // And anything of this session's that was held down when it
                // went. Nothing will ever release it otherwise, and the key it
                // is on would go on being swallowed from every window.
                //
                // Drained into the announce queue rather than dropped: the
                // session that is holding the key down is told it came up,
                // which is what a push-to-talk application needs to release
                // its microphone. Dropping the record would leave the other
                // end believing the key is still down for ever.
                let mut held: Vec<_> = Vec::new();
                let mut rest: Vec<_> = Vec::new();
                for (code, fired) in std::mem::take(&mut self.shortcuts_held) {
                    if fired.session == session {
                        held.push((code, fired));
                    } else {
                        rest.push((code, fired));
                    }
                }
                self.shortcuts_held = rest;
                for (_, fired) in held {
                    self.shortcuts_to_announce.push((false, fired));
                }
                // The press was also kept out of `suppressed_keys`, and that
                // record stays: the physical release is still in flight, and
                // it pairs with the suppression (`take_suppressed` swallows
                // it) while `finish_key_hold` finds no hold left to end. Pop
                // it here and the release would be forwarded to whichever
                // client has focus now — a key-up for a key that client
                // never saw go down. The announce above is what tells the
                // vanished session the key came up; the suppression record
                // is what keeps its release from leaking onward.
                self.flush_shortcuts();
                // A session that closes while its picker is still up takes
                // the pending request with it. Leaving `pending_shortcuts`
                // set would let a later confirm grant chords to a dead
                // session — and would block every later Bind behind a
                // dialogue nobody is answering. The picker itself is
                // cancelled, which refuses the waiting reply; the frontend
                // that closed the session is gone, so nothing is waiting on
                // the other end of that channel in any case.
                let picking_this = self
                    .pending_shortcuts
                    .as_ref()
                    .is_some_and(|(pending, _)| *pending == session);
                if picking_this {
                    self.cancel_screencast_pick();
                }
                if self.shortcuts.len() != before {
                    tracing::debug!("shortcuts: session {session} closed");
                }
            }
        }
    }

    /// Write a granted list into the table the key path reads.
    ///
    /// A session that binds twice replaces what it had rather than
    /// accumulating: `BindShortcuts` describes the shortcuts the application
    /// wants *now*, and a shortcut it has stopped asking for should stop being
    /// taken from the window under it.
    ///
    /// A chord another live session already holds is not granted a second
    /// time. `Bind` refuses duplicates before the picker ever comes up, but
    /// this is the last writer on the table — the remembered-grant fast path
    /// and the picker confirm both land here — so the refusal is enforced
    /// where it cannot be bypassed: a duplicate never enters `shortcuts`,
    /// and `shortcut_for` therefore never has two sessions to choose between.
    /// The guard matters most for the confirm path, where the chord was only
    /// checked against the table as it stood when the picker went up; a
    /// second session can take it through the remembered fast path while the
    /// dialogue is still open (that path never raises a picker). What
    /// survived is returned, so the caller answers with exactly what entered
    /// the table — an application told it holds a chord another session
    /// holds would wait for activations `shortcut_for` gives to the first.
    pub fn grant_shortcuts(
        &mut self,
        session: &zbus::OwnedObjectPath,
        app_id: &str,
        shortcuts: &[crate::shortcuts::Granted],
    ) -> Vec<crate::shortcuts::Granted> {
        self.shortcuts.retain(|grant| &grant.session != session);
        let mut granted = Vec::with_capacity(shortcuts.len());
        for shortcut in shortcuts {
            // Another session's row for the same chord wins: the first
            // grant is the one the person agreed to, and a second session
            // holding the same chord would make `shortcut_for` pick by
            // table order — silently, and differently every restart.
            if self.shortcuts.iter().any(|grant| {
                grant.shortcut.keysym == shortcut.keysym
                    && grant.shortcut.modifiers == shortcut.modifiers
            }) {
                tracing::info!(
                    "shortcuts: not granting {:?} to {app_id:?} — another session holds that chord",
                    shortcut.id
                );
                continue;
            }
            self.shortcuts.push(crate::shortcuts::Grant {
                session: session.clone(),
                app_id: app_id.to_owned(),
                shortcut: shortcut.clone(),
            });
            granted.push(shortcut.clone());
        }
        granted
    }

    /// Which granted shortcut a key press is, if it is one.
    ///
    /// Asked only after the compositor's own chords and the configured
    /// bindings have both declined it, so a shortcut can never take a key the
    /// desktop itself is using — an application that asks for `Mod4+Return`
    /// gets a grant that never fires rather than a terminal that stops
    /// opening.
    pub fn shortcut_for(
        &self,
        modifiers: &smithay::input::keyboard::ModifiersState,
        keysym: u32,
    ) -> Option<crate::shortcuts::Fired> {
        let wanted = crate::binding::Modifiers::from_state(modifiers);
        self.shortcuts
            .iter()
            .find(|grant| grant.shortcut.keysym == keysym && grant.shortcut.modifiers == wanted)
            .map(|grant| crate::shortcuts::Fired {
                session: grant.session.clone(),
                id: grant.shortcut.id.clone(),
            })
    }

    /// Announce everything the key filter noticed.
    ///
    /// Drained after the filter rather than inside it: the filter runs under
    /// the keyboard's own borrow, and a D-Bus write from there happens with
    /// the input path's lock held.
    pub fn flush_shortcuts(&mut self) {
        if self.shortcuts_to_announce.is_empty() {
            return;
        }
        let timestamp = self.start_time.elapsed().as_micros() as u64;
        for (activated, fired) in std::mem::take(&mut self.shortcuts_to_announce) {
            self.shortcut_signals
                .emit(activated, &fired.session, &fired.id, timestamp);
        }
    }

    /// Ask the user whether an application may drive this machine.
    ///
    /// The same overlay the screen-share chooser uses, and deliberately so: it
    /// is the one piece of the desktop that already means "somebody is asking
    /// for something and you are about to answer", it already takes the
    /// keyboard away from whatever had it, and it already puts itself back.
    /// What differs is the sentence at the top and the device set underneath
    /// it, both of which travel in the same `screencast.pick` event.
    ///
    /// Three refusals before the question is ever asked, and each one is the
    /// safe direction:
    ///
    /// A chooser already on screen refuses, as it does for a share. Two
    /// dialogues and one keyboard is a race the person cannot see, and the one
    /// they lose here hands over the machine.
    ///
    /// No desktop page to draw with refuses too, and this is where it parts
    /// company with the screen-share path. That path falls back to sharing the
    /// focused window without asking, because a compositor running without its
    /// shell is a test or a crash and a portal that never works is worse than
    /// one that shares a window. The same reasoning does not survive being
    /// applied to a keyboard: a machine that grants control of itself because
    /// its own user interface is broken has turned a shell bug into a way in.
    ///
    /// And an application that asked to see the desk as well gets nothing if
    /// there is nothing to show it, rather than a grant with no picture — it
    /// asked for both, and half of it is not what it agreed to drive.
    fn open_remote_picker(
        &mut self,
        devices: u32,
        types: Option<u32>,
        reply: async_channel::Sender<Result<crate::screencast::remote::Started, String>>,
    ) {
        // Nobody is at the desk to answer while it is locked, and a chooser
        // behind the lock screen would take the password. Refused before the
        // chooser is built, so no grant is left dangling.
        if self.locked {
            let _ = reply.try_send(Err("the session is locked".to_owned()));
            return;
        }
        if self.picker.is_some() {
            let _ = reply.try_send(Err("something else is already being chosen".to_owned()));
            return;
        }
        if !self.shell_can_draw() {
            // Said at warn rather than info: this is a request for the
            // keyboard that was turned down for a reason that has nothing to
            // do with the person who would have answered it, and the only
            // place that can be seen is here.
            tracing::warn!(
                "no desktop page is drawing, so refusing to let an application drive this machine"
            );
            let _ = reply.try_send(Err("there is nobody to ask".to_owned()));
            return;
        }

        let sources = match types {
            Some(types) => {
                let sources = self.screencast_sources(types);
                if sources.is_empty() {
                    let _ = reply.try_send(Err("there is nothing to share".to_owned()));
                    return;
                }
                sources
            }
            // A session that drives without watching. The chooser is then a
            // plain yes or no, which `Picker::step` already handles: an empty
            // list has no highlight to move.
            None => Vec::new(),
        };

        tracing::info!(
            "an application is asking to drive the {}",
            crate::screencast::remote::device_names(devices).join(", ")
        );
        self.raise_picker(
            sources,
            devices,
            Vec::new(),
            String::new(),
            crate::screencast::Reply::Remote(reply),
        );
    }

    /// Whether there is an engine in this process to be sent input.
    ///
    /// Narrower than it sounds, and deliberately false on every shipped build:
    /// only the `wpe` backend runs the page inside the compositor, and only
    /// that one needs pointer and key events forwarded to it by hand. The
    /// out-of-process backends are Wayland clients and receive their own.
    ///
    /// Which makes this the wrong question to ask about *drawing*, and asking
    /// it was a bug — see `shell_can_draw`.
    pub fn shell_is_up(&self) -> bool {
        #[cfg(feature = "wpe")]
        {
            !self.shells.is_empty()
        }
        #[cfg(not(feature = "wpe"))]
        {
            false
        }
    }

    /// Whether there is a desktop page on screen, whichever backend draws it.
    ///
    /// The question anything the shell has to *show* must ask. `shell_is_up`
    /// is about input and is false for every backend except `wpe`, so the
    /// screen-share chooser — which asked it — never appeared on any shipped
    /// build: `packages.default` is `cef`, and every request fell through to
    /// the no-shell fallback and shared the focused window without asking.
    /// That is a screen handed over on the strength of a keystroke nobody
    /// made, which is exactly what the chooser exists to prevent.
    ///
    /// A committed buffer rather than a live process: a page that has started
    /// and not yet painted cannot show anything either, and a chooser sent to
    /// one is a share that hangs until the timeout.
    pub fn shell_can_draw(&self) -> bool {
        #[cfg(feature = "wpe")]
        if self
            .shells
            .iter()
            .any(|page| page.desktop && page.owned.is_some())
        {
            return true;
        }
        self.shell_clients
            .iter()
            .any(|page| page.desktop && page.owned.is_some())
    }

    /// Everything the application could be given a picture of.
    ///
    /// Windows before monitors, and the focused window first: what somebody
    /// means to share is usually what they were just looking at, and the list
    /// is walked from the top.
    ///
    /// The sources that name nothing in particular — the whole desk, the
    /// focused window, the active monitor — come at the end of the group they
    /// belong to rather than at the top of it. They are the more useful answer
    /// for a long meeting and the more surprising one for a quick share, and
    /// the top of the list is what Enter picks without reading.
    fn screencast_sources(&self, types: u32) -> Vec<crate::screencast::Source> {
        let mut sources = Vec::new();
        if types & crate::screencast::SOURCE_WINDOW != 0 {
            let focused = self
                .views
                .get(self.focused)
                .filter(|view| view.mapped && view.capture_allowed);
            if let Some(view) = focused {
                sources.push(crate::screencast::Source::Window(view.id));
            }
            for view in self.views.iter() {
                if view.mapped
                    && view.capture_allowed
                    && Some(view.id) != focused.map(|view| view.id)
                {
                    sources.push(crate::screencast::Source::Window(view.id));
                }
            }
            // Only when there is a window to follow. Offered on an empty
            // desktop it is a choice that shares a black rectangle until
            // somebody opens something.
            if focused.is_some() {
                sources.push(crate::screencast::Source::FollowWindow);
            }
        }
        if types & crate::screencast::SOURCE_MONITOR != 0 {
            // The one being looked at first, for the same reason.
            let active = self
                .active_output
                .as_ref()
                .and_then(|name| self.output_by_name(name));
            if let Some(output) = active.clone() {
                sources.push(crate::screencast::Source::Output(output));
            }
            for output in self.space.outputs() {
                if Some(output) != active.as_ref() {
                    sources.push(crate::screencast::Source::Output(output.clone()));
                }
            }
            // Both of these are the one monitor there is on a laptop, so they
            // are offered only where they differ from a row already in the
            // list. Two rows that share the same picture is a choice that is
            // not one.
            if self.space.outputs().count() > 1 {
                sources.push(crate::screencast::Source::AllOutputs);
                sources.push(crate::screencast::Source::FollowOutput);
            }
        }
        sources
    }

    /// Send the chooser, or what is left of it, to the shell.
    fn notify_picker(&mut self) {
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        let id = picker.id;
        // A shortcuts request is its own message: there is nothing to
        // highlight and nothing to step through, and the rows are chords
        // rather than things to look at. Sent once — the list cannot change
        // while it is up — where a share re-sends on every keypress.
        if !picker.shortcuts.is_empty() {
            let app = picker.app.clone();
            let shortcuts = picker
                .shortcuts
                .iter()
                .map(|shortcut| viewport_ipc::ShortcutRow {
                    id: shortcut.id.clone(),
                    description: shortcut.description.clone(),
                    trigger: shortcut.chord.clone(),
                })
                .collect();
            self.notify(&Event::ShortcutsPick { id, app, shortcuts });
            return;
        }
        let selected = picker.selected as u32;
        let devices = picker.devices;
        let sources = picker
            .sources
            .iter()
            .map(|source| match source {
                crate::screencast::Source::Output(output) => {
                    let properties = output.physical_properties();
                    viewport_ipc::CastSource {
                        kind: "output".to_owned(),
                        label: output.name(),
                        detail: format!("{} {}", properties.make, properties.model)
                            .trim()
                            .to_owned(),
                    }
                }
                crate::screencast::Source::Window(id) => {
                    let view = self.views.get(*id);
                    viewport_ipc::CastSource {
                        kind: "window".to_owned(),
                        label: view.map(|view| view.title()).unwrap_or_default(),
                        detail: view.map(|view| view.app_id()).unwrap_or_default(),
                    }
                }
                // Said in full here rather than left to the shell to name: the
                // difference between sharing a monitor and sharing whichever
                // monitor you are on is the whole of what somebody is agreeing
                // to, and it has to be readable in the row.
                crate::screencast::Source::AllOutputs => viewport_ipc::CastSource {
                    kind: "all-outputs".to_owned(),
                    label: "All monitors".to_owned(),
                    detail: format!("{} screens, side by side", self.space.outputs().count()),
                },
                crate::screencast::Source::FollowWindow => viewport_ipc::CastSource {
                    kind: "follow-window".to_owned(),
                    label: "The focused window".to_owned(),
                    detail: "follows as you switch windows".to_owned(),
                },
                crate::screencast::Source::FollowOutput => viewport_ipc::CastSource {
                    kind: "follow-output".to_owned(),
                    label: "The active monitor".to_owned(),
                    detail: "follows as you move between screens".to_owned(),
                },
            })
            .collect();

        let event = Event::ScreencastPick {
            id,
            sources,
            selected,
            // Empty for a plain screen share, which is what the shell reads to
            // decide which of the two questions it is asking.
            devices: crate::screencast::remote::device_names(devices),
            purpose: if matches!(picker.reply, crate::screencast::Reply::InputCapture(_)) {
                "input-capture".to_owned()
            } else {
                String::new()
            },
        };
        self.notify(&event);
    }

    /// Move the highlight.
    pub fn step_screencast_pick(&mut self, delta: isize) {
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        picker.step(delta);
        self.notify_picker();
    }

    /// Agree to what is highlighted.
    ///
    /// The two kinds of chooser part company only here, at the answer. A
    /// screen share picks one row and starts a stream from it. A
    /// remote-desktop session grants the devices that were asked for — the
    /// whole set, because the chooser asks about the set and there is no row
    /// to leave out — and starts a stream as well if the application asked to
    /// watch as well as drive.
    ///
    /// Neither answer leaves from here when a stream was asked for: starting
    /// one no longer produces its node on the spot, so the reply is owed
    /// until PipeWire names it — `begin_cast` takes the reply and settles it
    /// from there. What still happens here is everything the chooser owes:
    /// the dialogue comes down, the keyboard goes back, and the shell is told
    /// the question was answered.
    ///
    /// Granting exactly what was asked for rather than less is worth being
    /// explicit about: the interface lets an implementation grant a subset,
    /// and a chooser that offered the devices one at a time would be a better
    /// dialogue. It is not what this one draws, and answering with a subset
    /// nobody chose would be inventing a decision.
    pub fn confirm_screencast_pick(&mut self) {
        let Some(mut picker) = self.picker.take() else {
            return;
        };
        if let Some(token) = picker.timeout_token.take() {
            self.loop_handle.remove(token);
        }
        let id = picker.id;
        let devices = picker.devices;
        let selected = picker.sources.into_iter().nth(picker.selected);
        let picker = crate::screencast::Answered {
            shortcuts: picker.shortcuts,
            restore: picker.restore,
            reply: picker.reply,
        };
        let mut shortcuts_answered = false;

        match picker.reply {
            crate::screencast::Reply::Cast(reply) => match selected {
                Some(source) => self.begin_cast(source, 0, crate::screencast::Reply::Cast(reply)),
                // A share with nothing selected is a chooser that had no rows,
                // which the screen-share path refuses before it ever gets
                // here. Answered rather than dropped all the same.
                None => {
                    let _ = reply.try_send(Err("nothing was chosen".to_owned()));
                }
            },
            crate::screencast::Reply::Remote(reply) => match selected {
                Some(source) => {
                    self.begin_cast(source, devices, crate::screencast::Reply::Remote(reply))
                }
                None => {
                    // A session that drives without watching: the grant is
                    // the whole answer, and nothing waits on PipeWire for it.
                    let _ = reply.try_send(Ok(crate::screencast::remote::Started {
                        devices,
                        cast: None,
                    }));
                }
            },
            crate::screencast::Reply::Shortcuts(reply) => {
                shortcuts_answered = true;
                match self.pending_shortcuts.take() {
                    Some((session, app_id)) => {
                        // The picker outlived its session only if the
                        // session closed without the `Close` arm seeing it —
                        // the arm above now cancels the picker in that case,
                        // so this is a belt-and-braces check on the same
                        // invariant: never grant to a session that is no
                        // longer the pending one, and never remember a grant
                        // nobody is left to hold. `pending_shortcuts` was
                        // taken, so a stale confirm cannot grant twice.
                        tracing::info!(
                            "{app_id:?} may hear {}",
                            crate::shortcuts::count(picker.shortcuts.len())
                        );
                        let granted = self.grant_shortcuts(&session, &app_id, &picker.shortcuts);
                        // Written down only now, so a refusal leaves no trace
                        // and the next launch asks again. What is written is
                        // what truly entered the table: remembering a chord
                        // another session claimed while this dialogue was up
                        // would resurrect it on the fast path forever.
                        self.shortcuts_store.remember(&app_id, &granted);
                        if granted.is_empty() {
                            let _ =
                                reply.try_send(Err("no shortcut here could be matched".to_owned()));
                        } else {
                            let _ = reply.try_send(Ok(granted));
                        }
                    }
                    // The request went away while the dialogue was up. Nothing
                    // to grant it to, and nothing to write down.
                    None => {
                        let _ = reply.try_send(Err("the request is gone".to_owned()));
                    }
                }
            }
            crate::screencast::Reply::InputCapture(reply) => {
                let _ = reply.try_send(Ok(devices));
            }
        }
        if shortcuts_answered {
            self.notify(&Event::ShortcutsPickDone { id });
        } else {
            self.notify(&Event::ScreencastPickDone { id });
        }
        self.restore_focus(picker.restore);
    }

    /// Agree to nothing, which the application is told is a refusal.
    pub fn cancel_screencast_pick(&mut self) {
        let Some(mut picker) = self.picker.take() else {
            // No picker up. A shortcuts request can still be pending only if
            // its dialogue was taken down by something other than this path
            // — clear it so a later confirm cannot grant to it.
            self.pending_shortcuts = None;
            return;
        };
        if let Some(token) = picker.timeout_token.take() {
            self.loop_handle.remove(token);
        }
        // Dropping the sender would answer too — the other end reads a closed
        // channel as no answer — but saying so keeps the reason in one place.
        self.pending_shortcuts = None;
        let shortcuts = !picker.shortcuts.is_empty();
        picker.reply.refuse("nothing was chosen");
        if shortcuts {
            self.notify(&Event::ShortcutsPickDone { id: picker.id });
        } else {
            self.notify(&Event::ScreencastPickDone { id: picker.id });
        }
        self.restore_focus(picker.restore);
    }

    /// Put the keyboard back where the chooser found it.
    ///
    /// A window that has closed in the meantime is left alone: focus stays
    /// nowhere, which is what it would have been anyway.
    fn restore_focus(&mut self, id: u32) {
        // The lock owns the keyboard while it is up. A chooser cancelled by
        // a lock gets here through its ordinary path, and this is what keeps
        // that path from handing the keyboard back to the window it found.
        if self.locked {
            return;
        }
        if self.views.get(id).is_some_and(|view| view.mapped) {
            crate::apply::focus_view(self, id);
        }
    }

    /// Start sharing one source, and owe the chooser its answer.
    ///
    /// The answer no longer leaves from here. The stream is started — which
    /// returns before PipeWire has named it, usually by a couple of
    /// milliseconds — so the reply waits on the name: the success goes out
    /// the moment it arrives, from the promise armed with
    /// [`crate::screencast::stream::Arrival::when_named`], and
    /// `finish_share` refuses it at the deadline if it never does. What this
    /// used to cost was the desktop itself: answering inline meant blocking
    /// the compositor's thread on the daemon, half a second at the ceiling,
    /// for a number that travels perfectly well on its own.
    ///
    /// `devices` rides along because a remote-desktop reply wraps the stream
    /// together with the grant, and both halves of that answer are known at
    /// different times; a plain screen share passes zero.
    fn begin_cast(
        &mut self,
        source: crate::screencast::Source,
        devices: u32,
        reply: crate::screencast::Reply,
    ) {
        let source_type = source.kind();
        // Written down before the share starts, because starting it takes the
        // source, and what a window is called has to be read while there is
        // still a window to ask.
        let remembered = self.remember_cast(&source);
        let begun = match self.start_cast(source) {
            Ok(begun) => begun,
            Err(e) => {
                reply.refuse(&e.to_string());
                return;
            }
        };
        let id = self.next_share;
        self.next_share += 1;

        // The success leaves from wherever the news arrives, which is the
        // PipeWire thread: everything it needs is owned data and a sender,
        // none of it the compositor's, so there is nothing to route back
        // through the event loop. The failure cannot leave from there —
        // refusing means tearing the stream back out of `casts`, and that
        // wants `&mut self` — which is what the deadline below is for.
        let (width, height) = (begun.size.w, begun.size.h);
        let success = reply.clone();
        // Both halves of the answer carry what was shared — the reply so the
        // application can ask again, and this record because the deadline
        // answers with it gone just as surely as the promise does with it
        // kept.
        let remembered_for_the_reply = remembered.clone();
        let name_for_the_log = begun.name.clone();
        begun.arrival.when_named(move |node| {
            tracing::info!("sharing {name_for_the_log} as pipewire node {node}");
            success.share(
                crate::screencast::portal::Started {
                    node,
                    width,
                    height,
                    source_type,
                    remembered: remembered_for_the_reply,
                },
                devices,
            );
        });

        self.pending_shares.push(PendingShare {
            id,
            arrival: begun.arrival,
            stream_id: begun.stream_id,
            name: begun.name,
            reply,
        });

        // Armed either way, because the two ends of this meet nowhere: the
        // success announces itself from another thread, and only this thread
        // may clear what is recorded about the share. At the deadline it
        // settles the question one way or the other — refusal and teardown
        // if the node never came, the record swept up if it did.
        if let Err(e) = self.loop_handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(
                crate::screencast::stream::NODE_TIMEOUT,
            ),
            move |_, _, state| {
                state.finish_share(id);
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            },
        ) {
            tracing::warn!("screencast: could not arm share timeout ({e}); cancelling");
            self.finish_share(id);
        }
    }

    /// Settle a share whose node was being waited on.
    ///
    /// Run once per share, at its deadline, whichever way it went. A named
    /// stream left only this record behind — its reply went out from the
    /// PipeWire thread the moment the node appeared — and the record goes
    /// now. Anything else is a share PipeWire never finished making: the
    /// refusal goes out from here, and the stream comes back out of
    /// `casts`, because a stream with no node is one no consumer can ever
    /// reach, and nobody but this deadline knows it exists.
    ///
    /// The tail runs either way. A share named before the deadline and stopped
    /// by its consumer inside that window is no longer in `casts` either: this
    /// record is the last thing keeping the connection up, and returning early
    /// on the already-answered path leaked one connection — and everything the
    /// daemon held behind it — for the rest of the session.
    fn finish_share(&mut self, id: u64) {
        let Some(at) = self.pending_shares.iter().position(|share| share.id == id) else {
            return;
        };
        let share = self.pending_shares.remove(at);

        // Claiming the failure is what keeps the two answers from ever both
        // going out. It succeeds unless the node arrived first — in which
        // case the Ok reply is already gone, the stream is a working one,
        // and there is nothing left to settle but the record this just took
        // out.
        if share.arrival.fail() {
            tracing::warn!(
                "pipewire never named the stream for {}, refusing the share",
                share.name
            );
            share
                .reply
                .refuse("pipewire did not give the stream a node");

            let before = self.casts.len();
            self.casts.retain(|cast| cast.stream.id != share.stream_id);
            if self.casts.len() != before {
                tracing::info!("took the unnamed stream for {} back", share.name);
            }
            if before > 0 && self.casts.is_empty() {
                self.notify(&viewport_ipc::Event::ScreencastActive { active: false });
            }
        }
        // The record is gone whichever way this settled, and it was one of the
        // two things holding the connection.
        self.release_pipewire_if_idle();
        // As in `stop_cast`: the deadline goes with the last share.
        self.pace_casts();
    }

    /// Say what is being shared in terms that outlive it.
    ///
    /// A window whose id names nothing is not written down: a token that
    /// restores to an empty app id and an empty title would match the first
    /// nameless window on the desk next time, which is a share of whatever
    /// happens to be open rather than of what was agreed to.
    fn remember_cast(
        &self,
        source: &crate::screencast::Source,
    ) -> Option<crate::screencast::Remembered> {
        use crate::screencast::{Remembered, Source};
        match source {
            Source::Output(output) => Some(Remembered::Output(output.name())),
            Source::Window(id) => {
                let view = self.views.get(*id)?;
                if !view.capture_allowed {
                    return None;
                }
                let (app_id, title) = (view.app_id(), view.title());
                (!app_id.is_empty() || !title.is_empty())
                    .then_some(Remembered::Window { app_id, title })
            }
            Source::AllOutputs => Some(Remembered::AllOutputs),
            Source::FollowWindow => Some(Remembered::FollowWindow),
            Source::FollowOutput => Some(Remembered::FollowOutput),
        }
    }

    /// Turn what was written down back into something to share, or nothing.
    ///
    /// Checked against what the application asked for as well as against what
    /// is on the desk: a token minted when a browser wanted either kind comes
    /// back when it wants only a window, and handing it a monitor because that
    /// is what it shared last time is a screen shared by a tab that asked for
    /// a tab.
    fn restore_source(
        &self,
        remembered: &crate::screencast::Remembered,
        types: u32,
    ) -> Option<crate::screencast::Source> {
        use crate::screencast::{Remembered, Source};
        if types & remembered.kind() == 0 {
            return None;
        }

        let source = match remembered {
            Remembered::Output(name) => Source::Output(self.output_by_name(name)?),
            Remembered::Window { app_id, title } => {
                Source::Window(self.remembered_window(app_id, title)?)
            }
            Remembered::AllOutputs => Source::AllOutputs,
            Remembered::FollowWindow => Source::FollowWindow,
            Remembered::FollowOutput => Source::FollowOutput,
        };
        // And that there is something behind it now. A following source with
        // nothing to follow starts a stream that would show a black rectangle
        // until somebody opened a window, which is worse than being asked.
        self.resolve_cast(&source).map(|_| source)
    }

    /// The window a remembered share meant, if it is still open.
    ///
    /// The choosing is `screencast::matching_window`, which is where it can be
    /// tested without a compositor around it.
    fn remembered_window(&self, app_id: &str, title: &str) -> Option<u32> {
        let open: Vec<_> = self
            .views
            .iter()
            .filter(|view| view.mapped && view.capture_allowed)
            .map(|view| crate::screencast::Open {
                id: view.id,
                app_id: view.app_id(),
                title: view.title(),
            })
            .collect();
        crate::screencast::matching_window(app_id, title, &open)
    }
}

#[cfg(test)]
mod screencast_pace_tests {
    use super::ViewportState;

    /// The cast clock has three reasons to keep running, and the third is a
    /// drawn share whose consumer has gone away where nothing can wake the
    /// compositor. Dropping that reason would be the reconnect bug back
    /// again; keeping it when a wake exists is a settled desktop paying a
    /// composite for a picture nobody is watching.
    #[test]
    fn the_cast_clock_stops_only_when_nothing_can_need_it() {
        assert!(!ViewportState::should_pace(false, false, false));
        assert!(ViewportState::should_pace(true, false, false));
        assert!(ViewportState::should_pace(false, true, false));
        assert!(ViewportState::should_pace(false, false, true));
        assert!(ViewportState::should_pace(true, true, true));
    }
}

#[cfg(test)]
mod cast_teardown_tests {
    /// A share's record outlives its reply by up to `NODE_TIMEOUT`, and the
    /// consumer can stop the stream inside that window. `stop_cast` then knows
    /// the record still needs the connection and rightly leaves it up; the
    /// deadline is the only thing left that can let it go — and it used to
    /// return early on the already-named path, leaving one connection, and
    /// everything the daemon held behind it, alive for the rest of the
    /// session. A live PipeWire connection cannot be built in a unit test, so
    /// the shape of the only path that settles a share is pinned instead.
    #[test]
    fn a_share_settled_after_its_node_arrived_still_releases_the_connection() {
        let source = include_str!("screencast.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn finish_share(")
            .expect("finish_share in the source");
        let rest = &source[start..];
        let end = rest.find("\n    }\n").map_or(rest.len(), |end| end + 6);
        let body = &rest[..end];

        // Only the guard that found no such record may leave early: a share
        // whose node did arrive still has to give the connection back.
        assert_eq!(
            body.matches("return;").count(),
            1,
            "finish_share must not return early once the record is in hand — the \
             already-named path is the one that leaked the connection"
        );
        let guard = body.find("return;").expect("the no-such-share guard");
        let release = body
            .find("self.release_pipewire_if_idle();")
            .expect("settling a share has to let an idle connection go");
        assert!(
            guard < release,
            "the release has to come after the only early return, so it runs \
             whichever way the share settled"
        );
        assert!(
            !body.contains("self.pipewire = None;"),
            "the emptiness rule lives in release_pipewire_if_idle, so no path can \
             acquire its own slightly different copy of it"
        );
    }
}

#[cfg(test)]
mod shortcuts_teardown_tests {
    use super::*;

    fn session_path(name: &str) -> zbus::OwnedObjectPath {
        zbus::OwnedObjectPath::try_from(format!("/org/freedesktop/portal/desktop/{name}").as_str())
            .expect("a session path")
    }

    fn granted(id: &str, chord: &str) -> crate::shortcuts::Granted {
        crate::shortcuts::Granted::from_request(&crate::shortcuts::Requested {
            id: id.to_owned(),
            description: "talk".to_owned(),
            trigger: chord.to_owned(),
        })
        .expect("a grantable chord")
    }

    fn modifiers(granted: &crate::shortcuts::Granted) -> smithay::input::keyboard::ModifiersState {
        smithay::input::keyboard::ModifiersState {
            shift: granted.modifiers.shift,
            ctrl: granted.modifiers.ctrl,
            alt: granted.modifiers.alt,
            caps_lock: false,
            logo: granted.modifiers.logo,
            num_lock: false,
            ..Default::default()
        }
    }

    fn harness_state() -> ViewportState {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        // No control socket: these paths never touch IPC, and a `None` path
        // keeps the state constructible whatever `TMPDIR` the test runner
        // points at — a `temp_dir()` socket path is rejected once the joined
        // staging path outgrows `sun_path` (107 bytes), which a deep scratch
        // directory does.
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        // No grant is remembered between tests, and no picker timeout is
        // needed for these paths: the store is in-memory and the picker is
        // driven by hand through confirm/cancel.
        state.shortcuts_store = crate::shortcuts::Store::default();
        state
    }

    /// A chord another session already holds is refused at pickup: the
    /// second application is told it got nothing rather than being granted a
    /// key that fires for somebody else — or, worse, shadowing the first
    /// grant so the first application stops hearing its own shortcut.
    #[test]
    fn a_chord_already_granted_elsewhere_is_refused_at_pickup() {
        let mut state = harness_state();
        let first = session_path("first");
        let second = session_path("second");
        let talk = granted("talk", "LOGO+q");

        state.grant_shortcuts(&first, "discord", std::slice::from_ref(&talk));

        let (reply, answer) = async_channel::bounded(1);
        state.handle_shortcuts(crate::shortcuts::Message::Bind {
            app_id: "obs".to_owned(),
            session: second.clone(),
            shortcuts: vec![crate::shortcuts::Requested {
                id: "talk".to_owned(),
                description: "talk".to_owned(),
                trigger: "LOGO+q".to_owned(),
            }],
            reply,
        });

        let refused = answer
            .try_recv()
            .expect("the second binder is answered at once, with no dialogue")
            .expect_err("a duplicate chord is a refusal, not an empty success");
        assert!(
            refused.contains("could be matched") || refused.contains("already"),
            "the refusal says why: {refused}"
        );
        assert!(
            state.shortcuts.iter().all(|grant| grant.session == first),
            "the second session holds nothing"
        );
        assert!(
            state.picker.is_none() && state.pending_shortcuts.is_none(),
            "no dialogue was raised for a chord that cannot be given"
        );
    }

    /// `grant_shortcuts` is the last writer on the table, so it refuses a
    /// duplicate chord itself: a confirm that lands after another session
    /// took the chord must not put two rows for one key into the table,
    /// where `shortcut_for` would pick by order.
    #[test]
    fn a_duplicate_chord_never_enters_the_table() {
        let mut state = harness_state();
        let first = session_path("first");
        let second = session_path("second");
        let talk = granted("talk", "LOGO+q");

        state.grant_shortcuts(&first, "discord", std::slice::from_ref(&talk));
        state.grant_shortcuts(&second, "obs", &[talk]);

        let rows: Vec<_> = state
            .shortcuts
            .iter()
            .filter(|grant| grant.shortcut.id == "talk")
            .collect();
        assert_eq!(rows.len(), 1, "one row for the chord, not two");
        assert_eq!(rows[0].session, first, "the first grant is the one kept");
    }

    /// Closing a session unregisters its bindings: the chord stops matching,
    /// `List` answers empty, and another session may then take the chord.
    #[test]
    fn closing_a_session_unregisters_its_bindings() {
        let mut state = harness_state();
        let first = session_path("first");
        let talk = granted("talk", "LOGO+q");
        state.grant_shortcuts(&first, "discord", std::slice::from_ref(&talk));

        let mods = modifiers(&talk);
        assert!(
            state.shortcut_for(&mods, talk.keysym).is_some(),
            "granted before the close"
        );

        state.handle_shortcuts(crate::shortcuts::Message::Close {
            session: first.clone(),
        });

        assert!(
            state.shortcuts.is_empty(),
            "the registration is gone with the session"
        );
        assert!(
            state.shortcut_for(&mods, talk.keysym).is_none(),
            "the chord no longer fires for a dead session"
        );

        let (reply, answer) = async_channel::bounded(1);
        state.handle_shortcuts(crate::shortcuts::Message::List {
            session: first,
            reply,
        });
        let held = answer
            .try_recv()
            .expect("List is answered")
            .expect("List succeeds");
        assert!(held.is_empty(), "a closed session lists nothing");

        // And the chord is free for the next session to ask about.
        let second = session_path("second");
        state.grant_shortcuts(&second, "obs", std::slice::from_ref(&talk));
        assert_eq!(state.shortcuts.len(), 1);
        assert_eq!(state.shortcuts[0].session, second);
    }

    /// A binding whose key is still held when its session closes is
    /// announced deactivated, not silently dropped: the other end is holding
    /// a microphone open on that key and has to hear that it came up.
    #[test]
    fn a_held_binding_is_announced_deactivated_when_its_session_closes() {
        let mut state = harness_state();
        let first = session_path("first");
        let other = session_path("other");
        let talk = granted("talk", "LOGO+q");
        state.grant_shortcuts(&first, "discord", std::slice::from_ref(&talk));
        state.shortcuts_held.push((
            talk.keysym,
            crate::shortcuts::Fired {
                session: first.clone(),
                id: "talk".to_owned(),
            },
        ));
        state.shortcuts_held.push((
            talk.keysym + 1,
            crate::shortcuts::Fired {
                session: other.clone(),
                id: "other-talk".to_owned(),
            },
        ));
        // The presses that fired both were kept out of the focused client.
        state
            .suppressed_keys
            .push(smithay::input::keyboard::Keysym::new(talk.keysym));
        state
            .suppressed_keys
            .push(smithay::input::keyboard::Keysym::new(talk.keysym + 1));

        state.handle_shortcuts(crate::shortcuts::Message::Close {
            session: first.clone(),
        });

        assert!(
            state
                .shortcuts_held
                .iter()
                .all(|(_, fired)| fired.session != first),
            "the dead session holds nothing down"
        );
        assert_eq!(
            state.shortcuts_held.len(),
            1,
            "another session's hold is untouched"
        );
        assert!(
            state.shortcuts_to_announce.is_empty(),
            "the deactivation was flushed, not left queued for a key that will never come"
        );
        // Both suppressions stay: the physical release of each press is
        // still in flight. Dropping the dead session's would forward its
        // key-up to whichever client has focus by then — a release for a
        // press that client never saw — while the deactivation announced
        // above is what tells the vanished session the key came up.
        assert_eq!(
            state.suppressed_keys.len(),
            2,
            "the dead session's press stays suppressed until its physical release arrives"
        );
        assert_eq!(
            state.suppressed_keys[0].raw(),
            talk.keysym,
            "the dead session's suppression is still paired with the release"
        );
        assert_eq!(
            state.suppressed_keys[1].raw(),
            talk.keysym + 1,
            "the other session's suppression is untouched"
        );
    }

    /// A confirm landing after another session took the chord while the
    /// picker was up must not resurrect it: the table keeps the first grant,
    /// the reply names only what survived, and the remembered set does not
    /// claim a chord the answering session never held.
    #[test]
    fn a_confirm_after_another_session_took_the_chord_keeps_the_first_grant() {
        let mut state = harness_state();
        let first = session_path("first");
        let second = session_path("second");
        let talk = granted("talk", "LOGO+q");

        // `second` asked first and the dialogue went up for it.
        let (reply, answer) = async_channel::bounded(1);
        state.pending_shortcuts = Some((second.clone(), "obs".to_owned()));
        state.picker = Some(crate::screencast::Picker {
            id: 9,
            sources: Vec::new(),
            selected: 0,
            restore: 0,
            devices: 0,
            shortcuts: vec![talk.clone()],
            app: "obs".to_owned(),
            reply: crate::screencast::Reply::Shortcuts(reply),
            timeout_token: None,
        });

        // Meanwhile `first` took the same chord through the remembered
        // fast path, which never raises a picker.
        state.grant_shortcuts(&first, "discord", std::slice::from_ref(&talk));

        // The person confirms the dialogue that is still up.
        state.confirm_screencast_pick();

        let refused = answer
            .try_recv()
            .expect("the picker is answered on confirm")
            .expect_err("nothing survived, so the answer is a refusal");
        assert!(
            refused.contains("could be matched"),
            "the refusal says why: {refused}"
        );
        let rows: Vec<_> = state
            .shortcuts
            .iter()
            .filter(|grant| grant.shortcut.keysym == talk.keysym)
            .collect();
        assert_eq!(rows.len(), 1, "one row for the chord, not two");
        assert_eq!(rows[0].session, first, "the first grant is the one kept");
        assert!(
            !state.shortcuts_store.covers("obs", &[talk]),
            "a chord the session never held is not remembered for it"
        );
    }

    /// Activation after the picking session closes must not grant: the
    /// dialogue is taken down with the session, the waiting reply is
    /// refused, and a confirm afterwards — a late keystroke landing on
    /// whatever picker is up next — grants nothing and remembers nothing.
    #[test]
    fn confirming_after_the_picking_session_closes_grants_nothing() {
        let mut state = harness_state();
        let session = session_path("picker");
        let talk = granted("talk", "LOGO+q");

        // The picker a Bind would raise: pending session, chords on the
        // picker, and the reply the bus thread is waiting on.
        let (reply, answer) = async_channel::bounded(1);
        state.pending_shortcuts = Some((session.clone(), "discord".to_owned()));
        state.picker = Some(crate::screencast::Picker {
            id: 7,
            sources: Vec::new(),
            selected: 0,
            restore: 0,
            devices: 0,
            shortcuts: vec![talk.clone()],
            app: "discord".to_owned(),
            reply: crate::screencast::Reply::Shortcuts(reply),
            timeout_token: None,
        });

        // The application goes away while the person is deciding.
        state.handle_shortcuts(crate::shortcuts::Message::Close { session });

        assert!(
            state.picker.is_none(),
            "the dialogue comes down with its session"
        );
        assert!(
            state.pending_shortcuts.is_none(),
            "no pending request is left for a later confirm to grant"
        );
        assert!(
            state.shortcuts.is_empty(),
            "nothing was granted to a dead session"
        );
        let refused = answer
            .try_recv()
            .expect("the waiting reply is answered, not left hanging")
            .expect_err("a closed picker is a refusal");
        assert!(!refused.is_empty());

        // A confirm arriving now — the keystroke that would have answered —
        // grants nothing and writes nothing down.
        state.confirm_screencast_pick();
        assert!(state.shortcuts.is_empty());
        assert!(
            !state.shortcuts_store.covers("discord", &[talk]),
            "a grant to a dead session is not remembered"
        );
    }

    /// A second Bind while a shortcuts picker is up is refused rather than
    /// queued behind it: overwriting `pending_shortcuts` would grant the
    /// second session's chords when the first dialogue is confirmed.
    #[test]
    fn a_second_bind_is_refused_while_a_picker_is_up() {
        let mut state = harness_state();
        let first = session_path("first");
        let second = session_path("second");

        let (reply, _answer) = async_channel::bounded(1);
        state.pending_shortcuts = Some((first.clone(), "discord".to_owned()));
        state.picker = Some(crate::screencast::Picker {
            id: 3,
            sources: Vec::new(),
            selected: 0,
            restore: 0,
            devices: 0,
            shortcuts: vec![granted("talk", "LOGO+q")],
            app: "discord".to_owned(),
            reply: crate::screencast::Reply::Shortcuts(reply),
            timeout_token: None,
        });

        let (reply2, answer2) = async_channel::bounded(1);
        state.handle_shortcuts(crate::shortcuts::Message::Bind {
            app_id: "obs".to_owned(),
            session: second.clone(),
            shortcuts: vec![crate::shortcuts::Requested {
                id: "mute".to_owned(),
                description: "mute".to_owned(),
                trigger: "LOGO+m".to_owned(),
            }],
            reply: reply2,
        });

        let refused = answer2
            .try_recv()
            .expect("the second binder is answered at once")
            .expect_err("a second bind under a live picker is a refusal");
        assert!(refused.contains("already being chosen"), "{refused}");
        // The first request is untouched: still pending, still the picker.
        assert_eq!(
            state.pending_shortcuts.as_ref().map(|(path, _)| path),
            Some(&first)
        );
        assert!(state.picker.is_some());
        assert!(state.shortcuts.is_empty(), "nothing was granted");
    }
}

#[cfg(test)]
mod screenshot_request_tests {
    use super::*;

    fn harness_state() -> ViewportState {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        // No control socket, for the reason the shortcuts harness gives: these
        // paths never touch IPC.
        ViewportState::new(&mut event_loop, display, None, false).expect("state")
    }

    /// One mapped output, so a screenshot request that names it is servable:
    /// the expiry below must be what drops a request, not the reap's other arm.
    fn harness_output(state: &mut ViewportState) -> smithay::output::Output {
        use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
        use smithay::utils::Transform;

        let output = Output::new(
            "UNIT-1".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Viewport".to_owned(),
                model: "Unit".to_owned(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        state.map_output_at(&output, (0, 0));
        output
    }

    fn capture() -> (
        crate::screenshot::Message,
        async_channel::Receiver<Result<String, String>>,
    ) {
        let (reply, answer) = async_channel::bounded(1);
        (
            crate::screenshot::Message::Capture {
                interactive: false,
                modal: false,
                reply,
            },
            answer,
        )
    }

    /// The vector is fed by a door with no flow control, so it is bounded
    /// before it is queued: a request past the cap is refused now rather than
    /// held with the others, where it would cost a full-screen read-back and
    /// leave an application waiting behind a backlog nobody will look at.
    #[test]
    fn a_flood_of_portal_screenshots_is_refused_past_the_cap() {
        let mut state = harness_state();

        let mut waiting = Vec::new();
        for _ in 0..crate::screenshot::MAX_PENDING_SCREENSHOTS {
            let (message, answer) = capture();
            state.handle_screenshot(message);
            waiting.push(answer);
        }
        assert_eq!(
            state.pending_screenshots.len(),
            crate::screenshot::MAX_PENDING_SCREENSHOTS,
            "the vector holds what it was given while there is room"
        );

        let (message, refused) = capture();
        state.handle_screenshot(message);
        assert_eq!(
            state.pending_screenshots.len(),
            crate::screenshot::MAX_PENDING_SCREENSHOTS,
            "one past the cap is not queued"
        );
        let answer = refused
            .try_recv()
            .expect("a request past the cap is answered at once");
        assert!(answer.is_err(), "and the answer is a refusal: {answer:?}");
        // Nothing was taken away from the requests already waiting.
        for waiting in &waiting {
            assert!(
                waiting.try_recv().is_err(),
                "a queued request was answered by somebody else's refusal"
            );
        }
    }

    /// A request that has waited out its deadline is dropped, which closes its
    /// reply channel and ends the application's portal call. Without that arm
    /// of the housekeeping tick a stalled capture pass leaves the entry and the
    /// call waiting for the rest of the session.
    #[test]
    fn a_request_past_its_deadline_is_dropped_and_answers_failed() {
        let mut state = harness_state();
        let output = harness_output(&mut state);

        // Exactly at the deadline: late, by the same boundary the portal
        // call's own wait ends on.
        let (reply, expired) = async_channel::bounded(1);
        state
            .pending_screenshots
            .push(crate::screenshot::PendingScreenshot {
                output: Some(output.clone()),
                window_id: None,
                reply,
                queued_at: std::time::Instant::now() - crate::screenshot::SCREENSHOT_TIMEOUT,
            });
        // And one inside its window, which must survive the same tick: it is
        // the request the capture pass is still going to serve.
        let (reply, waiting) = async_channel::bounded(1);
        state
            .pending_screenshots
            .push(crate::screenshot::PendingScreenshot {
                output: Some(output),
                window_id: None,
                reply,
                queued_at: std::time::Instant::now(),
            });

        state.reap_pending_screenshots();

        assert_eq!(
            state.pending_screenshots.len(),
            1,
            "the expired request is gone and the live one is kept"
        );
        assert!(
            matches!(expired.try_recv(), Err(async_channel::TryRecvError::Closed)),
            "its reply channel is closed, which the portal answers as a failed capture"
        );
        assert!(
            matches!(waiting.try_recv(), Err(async_channel::TryRecvError::Empty)),
            "the request still inside its window is untouched"
        );
    }
}

#[cfg(test)]
mod remote_clipboard_tests {
    use super::ViewportState;
    use smithay::reexports::calloop::EventLoop;
    use smithay::reexports::wayland_server::Display;
    use smithay::wayland::selection::data_device::current_data_device_selection_userdata;

    use crate::clipboard::Owner;
    use crate::screencast::portal::Message;

    fn harness_state() -> ViewportState {
        let mut event_loop = EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        // No control socket: this path never touches IPC, and a `None` path
        // keeps the state constructible whatever `TMPDIR` the test runner
        // points at.
        ViewportState::new(&mut event_loop, display, None, false).expect("state")
    }

    /// Who the compositor has made the clipboard's owner, if anyone.
    fn holder(state: &ViewportState) -> Option<Owner> {
        current_data_device_selection_userdata(&state.seat).map(|owner| owner.clone())
    }

    /// A remote copy the history kept is the compositor's to offer: that is
    /// how a local paste reads what the remote side copied.
    #[test]
    fn a_remote_copy_that_was_kept_is_offered() {
        let mut state = harness_state();
        state.handle_screencast(Message::ClipboardSet {
            text: "from the remote".to_owned(),
        });

        assert_eq!(state.clipboard.entries().len(), 1);
        assert_eq!(
            holder(&state),
            Some(Owner::History),
            "a local paste must read what the remote copied"
        );
    }

    /// A copy the history kept nothing of has nothing behind an offer, so
    /// claiming the selection for it would leave every local paste afterwards
    /// answering nothing (or the entry before it). The seat keeps whoever
    /// owned the clipboard already.
    #[test]
    fn a_remote_copy_with_nothing_kept_does_not_take_the_clipboard() {
        let mut state = harness_state();
        // The history turned off: `record` keeps nothing at all.
        state.clipboard.set_limit(0);
        state.handle_screencast(Message::ClipboardSet {
            text: "not kept".to_owned(),
        });
        assert!(state.clipboard.entries().is_empty());
        assert_eq!(
            holder(&state),
            None,
            "with nothing kept there is nothing to serve, so the selection is not taken"
        );

        // And whitespace, which is not an entry a picker can show.
        state.clipboard.set_limit(25);
        state.handle_screencast(Message::ClipboardSet {
            text: "  \n\t".to_owned(),
        });
        assert!(state.clipboard.entries().is_empty());
        assert_eq!(
            holder(&state),
            None,
            "a blank copy is not one to serve either"
        );
    }
}

#[cfg(test)]
mod consent_gate_tests {
    use super::no_consent_allowed;

    /// `VIEWPORT_UNSAFE_NO_CONSENT=1` is the headless test fallback, and like
    /// `VIEWPORT_IPC_TRUST_EXE` it is honoured only in a debug build. A
    /// release build refuses it, whether or not the variable is set, so an
    /// environment variable cannot bypass portal consent in a shipped build.
    #[test]
    fn the_no_consent_fallback_is_debug_build_only() {
        let on = Some(std::ffi::OsString::from("1"));
        assert!(
            no_consent_allowed(on.clone(), true),
            "a debug build honours VIEWPORT_UNSAFE_NO_CONSENT=1 for the headless tests"
        );
        assert!(
            !no_consent_allowed(on.clone(), false),
            "a release build must refuse VIEWPORT_UNSAFE_NO_CONSENT=1"
        );
        assert!(!no_consent_allowed(Some("0".into()), true));
        assert!(!no_consent_allowed(None, true));
        assert!(!no_consent_allowed(None, false));
    }

    /// The picker must decide through the build-gated helper rather than
    /// reading the environment itself: a direct `env::var` comparison in the
    /// fallback branch would mark the shipped behaviour unchanged.
    #[test]
    fn the_screencast_picker_gates_the_fallback_on_the_build_profile() {
        let source = include_str!("screencast.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn open_screencast_picker(")
            .expect("open_screencast_picker in the source");
        let rest = &source[start..];
        let end = rest
            .find("\n    }\n")
            .expect("the end of open_screencast_picker");
        let body = &rest[..end];
        assert!(
            body.contains("std::env::var_os(\"VIEWPORT_UNSAFE_NO_CONSENT\")"),
            "the picker has to read the escape hatch"
        );
        assert!(
            body.contains("no_consent_allowed(") && body.contains("cfg!(debug_assertions)"),
            "the fallback must be gated on cfg!(debug_assertions)"
        );
        assert!(
            body.contains("refusing screen sharing because no consent UI is available"),
            "the no-UI path still fails closed with a warning"
        );
    }
}
