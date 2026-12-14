// SPDX-License-Identifier: GPL-3.0-or-later
//
// HDR, global adaptive sync and output enable controls.

use super::*;

impl ViewportState {
    /// Whether an output is recorded as being in HDR.
    ///
    /// The cached half of the pair: asked of the connector it costs a DRM
    /// property read, and this is called for every screen on every layout
    /// announcement, every config reload and every auto-HDR decision. It is
    /// kept in step with the connector at the moments they can drift — a VT
    /// switch or a GPU reset (`restore_hdr`), a `set_hdr` that corrects it when
    /// the two disagree, and a modeset that rebuilds the connector state
    /// underneath it (`refresh_hdr_after_modeset`).
    pub fn hdr_enabled(&self, name: &str) -> bool {
        self.udev
            .as_ref()
            .map(|udev| {
                udev.surfaces()
                    .any(|surface| surface.output.name() == name && surface.hdr)
            })
            .unwrap_or(false)
    }

    /// Whether any renderer this session draws through has a colour pipeline.
    ///
    /// The DRM backend keeps one renderer per card and falls back to GLES on
    /// a card whose Vulkan cannot drive its outputs, so `hdr_capable` and
    /// `set_hdr` ask the card an output is on as well; this is the session's
    /// own answer, which is all a backend with no per-output renderer — the
    /// headless and nested ones, both GLES — has to give.
    pub fn renderer_colour_managed(&self) -> bool {
        self.udev.as_ref().is_some_and(|udev| {
            udev.devices
                .iter()
                .any(|device| device.renderer.colour_managed())
        })
    }

    /// Re-read one connector's HDR answers and correct the cached values them.
    ///
    /// Two cached facts about a `Surface` can outlive the connector they were
    /// read from: whether the output is in HDR (`surface.hdr`, what the render
    /// loop converts for and what the badge and every client are told), and
    /// whether it would accept HDR at all (`surface.hdr_capable`, what the
    /// toggles are offered against). Read once at bring-up, both are kept
    /// across events that rebuild the connector state underneath them — a
    /// modeset, which rebuilds connector state from what the compositor hands
    /// the driver, and a GPU reset that re-enumerates connectors on reactivation.
    /// `hdr.rs` names the same premise for its own pair: a commit the kernel
    /// accepted is not the state the connector settled in, and a later modeset
    /// rebuilds connector state from what this compositor passes to it.
    ///
    /// Asking the connector costs two full property enumerations, which is why
    /// [`Self::hdr_capable`] does not ask per layout snapshot. This does — once,
    /// at the moments the cached answers can have gone stale, which is what
    /// makes the cost nothing: a modeset and a reactivation are not per-frame
    /// events, and neither is the snapshot that follows them.
    pub fn refresh_connector_hdr(&mut self, name: &str) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let Some((id, connector)) = udev
            .outputs()
            .find(|(_, surface)| surface.output.name() == name)
            .map(|(id, surface)| (id, surface.connector))
        else {
            return;
        };
        let Some(gpu) = udev.devices.get(id.device) else {
            return;
        };
        let device = gpu.manager.device();
        let capable = crate::hdr::capable(device, connector);
        let enabled = crate::hdr::states(device, connector, true);
        if let Some(udev) = self.udev.as_mut() {
            if let Some(surface) = udev.surface_mut(id) {
                // Correcting the flag without re-issuing the switch: the
                // connector is the evidence. Where the flag said HDR and the
                // connector says SDR, leaving it is a frame composed for PQ
                // scanned out through SDR — the washed-out panel `hdr.rs`'s
                // read-back exists to keep off, one modeset later.
                surface.hdr_capable = capable;
                if surface.hdr && !enabled {
                    surface.hdr = false;
                    // Nothing put this screen in HDR any more, so the next
                    // decision has to be free to claim it again — the same
                    // rule `restore_hdr`'s refused restore follows.
                    self.auto_hdr.remove(name);
                    self.notify_output_colour(name);
                    self.notify_output_layout();
                    self.needs_render = true;
                }
            }
        }
    }

    /// Re-read an output's connector HDR state after a modeset.
    ///
    /// A modeset rebuilds connector state from what this compositor passes to
    /// it, and a driver may resolve a property to something else — so the
    /// cached `surface.hdr` can outlive the HDR the panel holds, leaving the
    /// surface converting for PQ on a panel the driver returned to SDR.
    /// Called on every successful modeset; the connector is asked here and
    /// nowhere per-frame.
    pub fn refresh_hdr_after_modeset(&mut self, name: &str) {
        self.refresh_connector_hdr(name);
    }

    /// Whether an output's display would accept HDR at all.
    ///
    /// The connector half of the answer is not read here: it was read once
    /// when the connector was brought up, and lives on the output's `Surface`
    /// as `hdr_capable` — two full property enumerations per screen is not
    /// something to repeat for every output in every layout snapshot. It is
    /// invalidated by a hotplug the only way it can be: the `Surface` goes
    /// with the cable and the replacement reads the connector again. It is
    /// also refreshed when a GPU is reactivated after a reset, which
    /// re-enumerates connectors without replacing a `Surface` — see
    /// [`Self::refresh_connector_hdr`].
    ///
    /// What is asked every time is this session's own state, because it is a
    /// fact about the session rather than the display. A shell that offers the
    /// toggle on a display that cannot take it offers a key that does nothing.
    pub fn hdr_capable(&self, name: &str) -> bool {
        // Nothing to offer while the pipeline is off: HDR is one of the
        // things it manages, and a toggle that cannot be honoured is a
        // switch that does nothing.
        if !self.cm_enabled {
            return false;
        }
        // `cm_enabled` says the pipeline was asked for, not that the renderer
        // driving this screen has one. GLES applies none of it — the
        // conversion is Vulkan-only — so offering the switch there is
        // offering a panel lit with an SDR image interpreted as PQ.
        if !self.renderer_colour_managed() {
            return false;
        }
        self.udev
            .as_ref()
            .and_then(|udev| {
                // By output rather than by surface, because the answer needs
                // the device as well as the connector: a connector handle is
                // device-local, so asking the primary about a monitor on the
                // second card reports a display that does support HDR as one
                // that does not — or answers from an unrelated connector that
                // happens to share the handle.
                let (id, surface) = udev
                    .outputs()
                    .find(|(_, surface)| surface.output.name() == name)?;
                let gpu = udev.devices.get(id.device)?;
                // And the renderer on that card: the session has one answer
                // above, but a second card can have fallen back to GLES while
                // the first is Vulkan, and this screen is drawn by the second.
                if !gpu.renderer.colour_managed() {
                    return None;
                }
                Some(surface.hdr_capable)
            })
            .unwrap_or(false)
    }

    /// Switch an output into or out of HDR.
    ///
    /// Two properties on the connector, because Smithay's DRM backend has no
    /// notion of either. The client half — a client saying what its content
    /// actually is, and the renderer converting — is already here; without it
    /// this would only make every SDR window look washed out.
    ///
    /// Two renderer answers gate it before anything is read or recorded: the
    /// session's (has any card a colour pipeline at all) and the card's own
    /// (the one that draws this screen). The card's cannot be left to the
    /// commit at the end: the connector states are read below and the
    /// connector-match path writes `surface.hdr` and answers `Ok` without
    /// committing anything, so a GLES card would be recorded as HDR — and the
    /// badge and every client told so — for a picture nothing converts.
    pub fn set_hdr(&mut self, name: &str, enabled: bool) -> anyhow::Result<()> {
        if !self.cm_enabled {
            anyhow::bail!("colour management is switched off (render:cm_enabled)");
        }
        // Before the connector is touched: the conversion this switch exists
        // for is the renderer's, and only Vulkan has one. A session on GLES —
        // a virtual machine, `VIEWPORT_RENDERER=gles`, or a Vulkan bring-up
        // that fell back — would otherwise program the panel into PQ, light
        // it with an SDR image, record the output as HDR and tell every client
        // and the shell so. Say why instead of doing it.
        if !self.renderer_colour_managed() {
            let reason = format!(
                "{name}: the renderer has no colour pipeline (OpenGL); \
                 HDR needs the Vulkan renderer"
            );
            tracing::warn!("{reason}");
            anyhow::bail!(reason);
        }
        let Some(udev) = self.udev.as_mut() else {
            anyhow::bail!("HDR needs the drm backend");
        };
        let Some((crtc, connector)) = udev
            .outputs()
            .find(|(_, surface)| surface.output.name() == name)
            .map(|(id, surface)| (id, surface.connector))
        else {
            anyhow::bail!("no such output");
        };

        // The card this screen is on. A connector handle means nothing on any
        // other, so asking the primary about a monitor plugged into the second
        // card either finds nothing — and reports a display that does support
        // HDR as one that does not — or finds an unrelated connector with the
        // same handle and turns HDR on for the wrong screen.
        let Some(gpu) = udev.devices.get(crtc.device) else {
            anyhow::bail!("no such gpu");
        };

        // This card's renderer, before anything is read or recorded. The
        // session-level answer above is not enough for one screen: a second
        // card can have fallen back to GLES while the first is Vulkan, and
        // this screen is drawn by the second. It has to be asked here — ahead
        // of the record bookkeeping below — because the connector-match path
        // further down records the requested state and answers `Ok` without
        // committing anything (`current == enabled`), and a screen recorded
        // as HDR on a card that cannot convert for it is a panel lit with an
        // SDR image that the badge and every client are told is PQ. The
        // states read and the commit below are only worth reaching on a
        // renderer that can honour them, whichever of the two would have
        // answered the request.
        //
        // Switching *out* of HDR needs no pipeline and is never refused here:
        // the one case where a GLES card can hold a screen in HDR is a
        // fallback after a reset, and leaving it there would be the panel
        // this switch exists to put back.
        if enabled && !gpu.renderer.colour_managed() {
            let reason = format!(
                "{name}: the renderer on gpu {} has no colour pipeline (OpenGL); \
                 HDR needs the Vulkan renderer",
                crtc.device
            );
            tracing::warn!("{reason}");
            anyhow::bail!(reason);
        }
        let device = gpu.manager.device();

        // What this compositor recorded it did, and what the connector is in
        // now — two different things. A VT switch hands every connector back at
        // the console's own state, `Colorspace` at its default and the metadata
        // cleared, in the same pass that resets the gamma ramps, while the flag
        // that records the decision survives it. Reading the connector costs
        // one ioctl per request, and only requests pay it.
        //
        // Both halves of the connector's answer are asked, because neither one
        // is the pair: `enabled` names the colorspace, `states` compares the
        // metadata frame with the one this compositor would send.
        let recorded = udev.surface(crtc).is_some_and(|surface| surface.hdr) == enabled;
        let current = crate::hdr::enabled(device, connector);

        // A request for the state the output already holds is a no-op, and does
        // not pay for the two atomic commits below — a reload that leaves the
        // HDR setting alone used to program it again on every head.
        //
        // The record alone does not decide it. A modeset rebuilds connector
        // state from what this compositor passes to it, and a driver may
        // resolve a property to something else, so the record can outlive the
        // state it describes — and a request to put the screen back then skips
        // itself forever, leaving a panel in SDR that every client and the
        // shell are told is in HDR. So the connector has to state the requested
        // state as well; that is also what makes this work after a VT switch,
        // where the panel is back in SDR while the flag still says HDR.
        if recorded && crate::hdr::states(device, connector, enabled) && current == enabled {
            return Ok(());
        }

        // The record agrees with nothing here, but the panel may already hold
        // the requested state — the case the flag-only guard could never leave:
        // after a VT switch it made both the `output.hdr` toggle and automatic
        // HDR ask for an HDR screen and be told there was nothing to do, while
        // the panel stayed in SDR. Nothing has to be committed, but the record
        // disagrees with the panel and everything else answers from it: the
        // render loop converts into whatever it says, and the badge and every
        // client are told. Correct it here and announce it, rather than
        // committing a state the panel already holds — a refused commit would
        // return early and leave the record lying.
        if current == enabled && crate::hdr::states(device, connector, enabled) {
            if let Some(surface) = udev.surface_mut(crtc) {
                surface.hdr = enabled;
            }
            self.notify_output_colour(name);
            self.notify_output_layout();
            self.needs_render = true;
            return Ok(());
        }

        if !crate::hdr::capable(device, connector) {
            anyhow::bail!("the display does not offer BT.2020 with PQ metadata");
        }
        crate::hdr::set(device, connector, enabled)?;

        if let Some(surface) = udev.surface_mut(crtc) {
            surface.hdr = enabled;
        }
        tracing::info!("{name}: HDR {}", if enabled { "on" } else { "off" });

        // The renderer converts into whatever the output is in, so it has to
        // be told what that now is — otherwise every window is reinterpreted
        // rather than converted, which is the washed-out look this exists to
        // avoid.
        //
        // Not set here: the renderer has one output description and both
        // monitors draw through it, so setting it when a single display went
        // HDR converted everything on both — an SDR desktop reinterpreted as
        // PQ, which is the washed-out white the other screen showed. The
        // description belongs to whichever output is being drawn, so it is
        // set per frame in `udev::render` from that surface's own state, using
        // `hdr::HDR_DESCRIPTION` — the one definition of it, so the switch
        // recorded above and the frame actually drawn can never disagree.

        // The clients, too. They were told what this output was when they
        // connected and have no way to notice it changed, so a screen switched
        // into HDR goes on being drawn for by every one of them as though it
        // were SDR until it is said out loud.
        self.notify_output_colour(name);
        // And the shell, which draws the HDR badge from this.
        self.notify_output_layout();

        // Everything on screen was drawn for the old colour space.
        self.needs_render = true;
        Ok(())
    }

    /// Put back the HDR connector state that a handover of the device dropped.
    ///
    /// A VT switch and a GPU reset are the same pass over the card: the
    /// compositor loses the device, and everything it had programmed on the
    /// connectors goes with it. The gamma ramp is restored because the kernel
    /// reset it and the client that set one has no way to know; `Colorspace`
    /// and `HDR_OUTPUT_METADATA` are reset by the same handover, and a screen
    /// this compositor had switched into HDR came back in SDR while the flag it
    /// records the decision in — what the render loop converts for, what the
    /// badge draws and what every client is told — still said HDR.
    ///
    /// The flag is what names the screens to ask about: it is the only record
    /// of which ones were in HDR, and `set_hdr` commits only where the
    /// connector disagrees, so a screen the kernel handed back still in HDR
    /// costs a property read and nothing else.
    pub fn restore_hdr(&mut self) {
        let Some(udev) = self.udev.as_ref() else {
            return;
        };
        let names: Vec<String> = udev
            .surfaces()
            .filter(|surface| surface.hdr)
            .map(|surface| surface.output.name())
            .collect();

        for name in names {
            if let Err(e) = self.set_hdr(&name, true) {
                // The panel is not in HDR, so nothing may go on saying it is —
                // and no client or badge may be left reading the flag. Give the
                // switch up rather than reporting a screen lit in PQ that is
                // not: this is the same rule `hdr::set` follows when the frame
                // it would send does not read back, applied one level up.
                tracing::warn!("{name}: could not put HDR back after the handover: {e:#}");
                if let Some(udev) = self.udev.as_mut() {
                    if let Some(surface) = udev
                        .surfaces_mut()
                        .find(|surface| surface.output.name() == name)
                    {
                        surface.hdr = false;
                    }
                }
                // Nothing here put this screen in HDR any more, so the next
                // decision has to be free to claim it again.
                self.auto_hdr.remove(&name);
                self.notify_output_colour(&name);
                self.notify_output_layout();
            }
        }

        // A re-decision is owed either way: the screens were switched for
        // windows that a pause and a resume did not move, and whatever was
        // recorded about the session the switches were made in is stale.
        self.auto_hdr_pending = true;
        self.needs_render = true;
    }

    /// Turn variable refresh on or off for every output that supports it.
    ///
    /// Whole-session policy rather than a per-output switch, as in C
    /// (`src/output.c:315`): the config key is not under `outputs`, and a
    /// display that cannot do it says so rather than failing the commit.
    ///
    /// What each head is *asked* for is still its own answer, though. A head
    /// with a `vrr` override keeps it — this default fills in for the heads
    /// that have none — and an on-demand head still waits for a fullscreen
    /// window before it is switched on. Asking every surface for `enabled`
    /// instead switched a head configured `vrr = "off"` back on at startup and
    /// then left the frame loop to switch it off again on the next frame.
    pub fn set_adaptive_sync(&mut self, enabled: bool) {
        self.adaptive_sync = enabled;
        // Worked out before the backend is borrowed: `desired_vrr` reads the
        // space and the views, which the surfaces borrow would not allow.
        let Some(wanted) = self.udev.as_ref().map(|udev| {
            udev.surfaces()
                .map(|surface| (surface.output.clone(), self.desired_vrr(&surface.output)))
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let now = std::time::Instant::now();
        let mut changed = false;
        for surface in udev.surfaces_mut() {
            let name = surface.output.name();
            let Some(&want) = wanted
                .iter()
                .find(|(output, _)| *output == surface.output)
                .map(|(_, want)| want)
            else {
                continue;
            };
            let before = self
                .output_vrr_effective
                .get(&name)
                .copied()
                .unwrap_or(false);
            // A refusal already measured under these conditions holds until
            // its backoff runs out, exactly as in `update_output_vrr`: the
            // failed DRM call is what the backoff exists to stop paying, and
            // a head whose per-head mode did not move is bought nothing by
            // being asked again here.
            if surface.vrr_retry_at.is_some_and(|at| at > now) {
                continue;
            }
            let result = surface
                .drm_output
                .with_compositor(|compositor| compositor.use_vrr(want));
            match result {
                Ok(()) => {
                    // Asked, not assumed: a compositor that accepted the
                    // request can still report the property off, and the
                    // layout, the badge and every client are told from the
                    // effective answer.
                    let effective = surface
                        .drm_output
                        .with_compositor(|compositor| compositor.vrr_enabled());
                    self.output_vrr_effective.insert(name.clone(), effective);
                    self.output_vrr_wanted.insert(name.clone(), want);
                    surface.vrr_refused = None;
                    surface.vrr_retry_at = None;
                    tracing::info!(
                        "adaptive sync {} on {}",
                        if effective { "on" } else { "off" },
                        name
                    );
                    changed |= effective != before;
                    // The conditions a tearing refusal was measured under
                    // just changed, so the answer may have changed with it.
                    surface.clear_tearing_refusal();
                }
                // Not an error worth stopping for: most panels do not do it,
                // and asking is how you find out. The refusal is recorded on
                // the surface so the retry comes on its clock instead of
                // immediately, and `output_vrr_wanted` is left alone for the
                // reason `update_output_vrr` gives: a refused request written
                // there reads as "already in force" and is never asked again.
                Err(e) => {
                    if surface.vrr_refused != Some(want) {
                        surface.vrr_refused = Some(want);
                        tracing::debug!("adaptive sync unavailable on {name}: {e}");
                    }
                    surface.vrr_retry_at = Some(now + crate::udev::VRR_REFUSAL_BACKOFF);
                }
            }
        }
        // What the heads now report is part of the layout the shell and every
        // output-management client read, so a change here has to reach them.
        if changed {
            self.notify_output_layout();
        }
    }

    /// Turn every output on or off.
    ///
    /// Blanking is a DRM state change rather than drawing black: a black frame
    /// still lights the panel, and the point is that the monitor sleeps.
    pub fn set_outputs_enabled(&mut self, enabled: bool) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let step = crate::output_power::blank_step(udev.blanked, enabled);
        if !step.commits() {
            // Already in the requested state: a second wake (two input events
            // in one burst) must not reset every buffer and tell every watcher
            // a second time.
            return;
        }
        udev.blanked = !enabled;
        tracing::info!("outputs {}", if enabled { "on" } else { "off" });

        if step.turns_on() {
            // Nothing to undo explicitly: `clear` re-enables on the next
            // queued frame. But vblank cannot provide one — nothing has been
            // queued since the screens went off — so the frame has to be asked
            // for.
            for surface in udev.surfaces_mut() {
                surface.pending = false;
                surface.queued_at = None;
                // Everything that was on screen went with the blanking, and
                // the damage history does not know it. Without this the screen
                // comes back holding whatever last moved and nothing else.
                surface.drm_output.reset_buffers();
            }
            self.needs_render = true;
        } else {
            for surface in udev.surfaces_mut() {
                // DPMS off and every plane disabled, rather than a black frame: a
                // black frame still lights the panel, and the point is that the
                // monitor sleeps.
                if let Err(e) = surface
                    .drm_output
                    .with_compositor(|compositor| compositor.clear())
                {
                    tracing::warn!("could not blank an output: {e}");
                }
                // No frame is in flight now, and none will be until the screens
                // come back. The clock on it goes too: the watchdog measures a
                // stall from `queued_at`, and a flip abandoned here is not a GPU
                // that stopped answering.
                surface.pending = false;
                surface.queued_at = None;
            }
        }

        // A session blank is a power change and the protocol has to hear about
        // it. Only `set_output_power` used to call `changed`, so an idle or
        // lock blank left every watcher reading On while the panel slept. The
        // effective state is the same pair of gates the backend itself skips
        // on (`blanked || !powered`), so a display a client switched off stays
        // off when the session-wide blank lifts.
        let blanked = udev.blanked;
        for surface in udev.surfaces() {
            let on = crate::output_power::effective_output_power(surface.powered, blanked);
            self.output_power_state.changed(&surface.output, on);
        }

        // A windowsOut fade is drawn by the render path, and the backends
        // return before it while `blanked` is set — so a fade still on screen
        // and a close queued for one would sit here, holding a dead `Window`
        // and its read-back buffers, for as long as the desk stays dark.
        // Nothing can be seen to fade on a screen that is off.
        if blanked {
            self.drop_fade_frames();
            // The same stranded fate for a queued portal screenshot: its
            // serving pass skips blanked outputs (`service_screencopy`
            // returns before it), and a blank can outlast the deadline the
            // queue keeps, so it would sit here until the tick reaps it
            // through `output_powered` — exactly the wait the fade drop above
            // already refuses. Answer it now instead.
            self.drop_all_pending_screenshots();
        }
    }
}

#[cfg(test)]
mod output_control_tests {
    /// One method of `ViewportState`, out of its source, up to its own closing
    /// brace: inner blocks close deeper, so the first line that holds four
    /// spaces and a brace is the end of the method.
    fn method_body<'a>(source: &'a str, name: &str) -> &'a str {
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find(name)
            .unwrap_or_else(|| panic!("{name} in the source"));
        let rest = &source[start..];
        let end = rest.find("\n    }").map_or(rest.len(), |end| end + 6);
        &rest[..end]
    }

    /// A request for the state the connector already holds is a no-op, so what
    /// decides that has to be the connector. A guard on the cached flag made the
    /// switch do nothing in the one case it is needed: a VT switch hands the
    /// panel back in SDR and leaves the flag saying HDR, and then both the
    /// `output.hdr` toggle and automatic HDR were told there was nothing to do.
    #[test]
    fn the_hdr_guard_asks_the_connector_not_the_cached_flag() {
        let body = method_body(include_str!("output_controls.rs"), "pub fn set_hdr");
        assert!(
            body.contains("crate::hdr::enabled("),
            "the no-op guard has to read the connector, which a VT switch resets"
        );
        assert!(
            !body.contains("surface.hdr == enabled"),
            "the cached flag is not the connector: it survives a switch the panel does not"
        );
        assert!(
            body.contains("notify_output_colour(") && body.contains("notify_output_layout("),
            "a stale record corrected without a commit still has to be told to the clients \
             and the shell badge that read it"
        );
    }

    /// Putting the connector state back is only worth half as much if the
    /// cached flag is left saying HDR when the commit was refused: the render
    /// loop converts for the flag, and the badge and every client are told from
    /// it. The panel is the thing that can be seen.
    #[test]
    fn a_refused_restore_gives_the_switch_up_rather_than_the_panel() {
        let body = method_body(include_str!("output_controls.rs"), "pub fn restore_hdr");
        assert!(
            body.contains("self.set_hdr(&name, true)"),
            "the state to put back is the one the flag records"
        );
        assert!(
            body.contains("surface.hdr = false"),
            "a screen the commit could not put back is not one to report as HDR"
        );
        assert!(
            body.contains("auto_hdr.remove("),
            "a screen this code no longer holds in HDR has to be claimable again"
        );
        assert!(
            body.contains("auto_hdr_pending = true"),
            "the decision was made about a session that no longer exists"
        );
    }

    /// Both handovers reset the same connector properties in the same pass that
    /// resets the gamma ramps, and both used to restore only the ramp. Checked
    /// at both sites, because fixing one and not the other is a panel that comes
    /// back dark in HDR on a VT switch and not after a GPU reset — the kind of
    /// difference nobody finds on purpose.
    #[test]
    fn both_paths_that_hand_the_device_back_put_hdr_back() {
        let resume = method_body(include_str!("../udev.rs"), "pub fn on_session_resumed");
        let reset = method_body(include_str!("../recovery.rs"), "fn reactivate_device");
        for (path, body) in [
            ("a session resume", resume),
            ("a device reactivation after a reset", reset),
        ] {
            assert!(
                body.contains("self.restore_gamma();"),
                "{path}: the pass this is about is the one that restores the ramp"
            );
            assert!(
                body.contains("self.restore_hdr();"),
                "{path}: the same pass reset the HDR connector properties, so it has to \
                 put them back too"
            );
        }
        assert!(
            resume.find("self.restore_hdr();") < resume.find("self.render(id);"),
            "the panel has to be put back before the first frame is drawn into it"
        );
    }

    /// The connector's answer is cached on its `Surface` (`udev::Surface::
    /// hdr_capable`), read when the output came up. This function answers from
    /// the snapshot on every layout change — once per output, twice per
    /// `notify_output_layout` with one shell — so asking the connector here
    /// was fifty-six DRM ioctls per screen for a bar's exclusive zone moving.
    /// A `ViewportState` with a DRM backend cannot be built in a unit test, so
    /// the wiring is checked against the source, as the frame-barrier and
    /// auto-HDR guards are.
    #[test]
    fn hdr_capability_is_answered_from_the_cached_connector_read() {
        let body = method_body(include_str!("output_controls.rs"), "pub fn hdr_capable");
        assert!(
            body.contains("surface.hdr_capable"),
            "the answer must come from the Surface's cached connector read"
        );
        assert!(
            !body.contains("crate::hdr::capable"),
            "the layout snapshot must not enumerate the connector properties again"
        );
    }

    /// The blank path is the one that changes power without any client asking,
    /// and it is exactly the path that used to leave output-power watchers
    /// reading On. The helper's truth table cannot catch a missing `changed`
    /// call, so the shape of the one function that has to make it is checked
    /// against the source, as the frame-barrier guards do.
    #[test]
    fn the_blank_path_notifies_output_power_watchers() {
        let source = include_str!("output_controls.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn set_outputs_enabled")
            .expect("set_outputs_enabled in the source");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("effective_output_power"),
            "how the blank path answers has to match the backend's own power gate"
        );
        assert!(
            body.contains("output_power_state.changed("),
            "set_outputs_enabled must tell output-power watchers about a blank"
        );
    }

    /// `adaptive_sync` is the session-wide default, not an override of a
    /// head's own `vrr` mode: a head pinned off stays off, an on-demand head
    /// still waits for a fullscreen window, and what is recorded is what the
    /// compositor reports rather than what was asked of it. The startup path
    /// needs a DRM backend, so its contract is pinned on the source.
    #[test]
    fn adaptive_sync_applies_each_heads_own_answer() {
        let body = method_body(
            include_str!("output_controls.rs"),
            "pub fn set_adaptive_sync",
        );
        assert!(
            body.contains("self.desired_vrr("),
            "each surface has to be asked for its own head's answer, not for the \
             session-wide default"
        );
        assert!(
            body.contains("compositor.use_vrr(want)"),
            "the per-head answer is what reaches the hardware"
        );
        assert!(
            body.contains("compositor.vrr_enabled()"),
            "the effective value is the compositor's read-back, not the request: a \
             request that was taken can still leave the property off"
        );
        assert!(
            body.contains("surface.vrr_retry_at = Some("),
            "a refused request has to arm the backoff the frame loop already honours, \
             or the panel that cannot do it is asked again on the next frame"
        );
        assert!(
            body.contains("notify_output_layout()"),
            "what the head now reports is part of the layout its clients read"
        );
    }

    /// The wraps-up test above checks that watchers hear about a blank. This one
    /// checks the other half of a blank: the render path is the only drain for
    /// kept frames and queued closes and it is behind the `blanked` gate, so the
    /// blank path has to let them go itself. Without that, a close queued just
    /// before the screens went off keeps its dead `Window` and its read-back
    /// buffers for as long as the desk stays dark.
    #[test]
    fn the_blank_path_drops_the_fade_queues() {
        let source = include_str!("output_controls.rs");
        let body = method_body(source, "pub fn set_outputs_enabled");
        assert!(
            body.contains("drop_fade_frames()"),
            "the blank path must release the kept frames and queued closes the \
             render path can no longer reach"
        );
        assert!(
            body.contains("if blanked {"),
            "and only while the screens are off: a wake keeps whatever fade was interrupted"
        );
        assert!(
            body.contains("drop_all_pending_screenshots()"),
            "the blank path must also answer queued portal screenshots now: their serving pass skips blanked outputs, so left queued they sit until the tick reaps them through output_powered"
        );
    }

    /// The connector-match correction below is a write to the record that
    /// commits nothing: it answers `Ok` on a panel that already holds the
    /// requested state. A per-card colour guard placed after it would let a
    /// GLES card — a mixed multi-GPU desk, where the session-level answer is
    /// yes because another card is Vulkan — record this screen as HDR and
    /// tell the shell and every client so, for a picture nothing converts.
    /// So the card's guard has to come before the record is read or written.
    #[test]
    fn the_per_card_colour_guard_runs_before_the_record_is_corrected() {
        let body = method_body(include_str!("output_controls.rs"), "pub fn set_hdr");
        let guard = body
            .find("if enabled && !gpu.renderer.colour_managed()")
            .expect("set_hdr has to ask the card's own renderer");
        let connector_match = body
            .find("if current == enabled && crate::hdr::states(device, connector, enabled)")
            .expect("the connector-match correction");
        let first_record = body
            .find("surface.hdr = ")
            .expect("set_hdr records the switch");
        assert!(
            guard < connector_match,
            "the card's guard must run before the path that records without committing, \
             or a GLES card is recorded as HDR"
        );
        assert!(
            guard < first_record,
            "nothing may write the record before the card is known to convert for it"
        );
        assert!(
            body.matches("gpu.renderer.colour_managed()").count() == 1,
            "one guard, in one place: a second copy further down is one that can be \
             reached too late"
        );
        assert!(
            !body.contains("if !gpu.renderer.colour_managed()"),
            "switching out of HDR needs no colour pipeline, so the guard is on \
             switching into it"
        );
    }

    /// The no-op path in `set_hdr` is the one that can leave a screen stuck: it
    /// compares this compositor's record of what it did, and a modeset or a
    /// driver can take the connector out of the state that record describes. If
    /// the record alone decides the no-op, every later request to put the screen
    /// back skips itself. The connector read is what the flag is checked
    /// against, so the shape of the function is checked against the source.
    #[test]
    fn the_no_op_hdr_path_asks_the_connector() {
        let source = include_str!("output_controls.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn set_hdr(")
            .expect("set_hdr in the source");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = &rest[..end];

        let recorded = body
            .find("let recorded = udev")
            .expect("set_hdr records what the output claims");
        let states = body
            .find("crate::hdr::states(device, connector, enabled)")
            .expect("set_hdr must ask the connector, not only the record");
        let no_op = body
            .find("return Ok(())")
            .expect("the already-in-that-state path");
        assert!(
            recorded < states,
            "the record is gathered before the device is borrowed"
        );
        assert!(
            states < no_op,
            "the no-op return has to follow the read of the connector"
        );
        assert!(
            body[..no_op].contains("if recorded && crate::hdr::states("),
            "the no-op has to be gated on the connector stating that state"
        );
    }

    /// A manual `output.hdr` toggle is the user's switch, not automatic HDR's:
    /// it has to take the record of whatever auto-HDR switched, or the user's
    /// choice is undone when the window leaves. The toggle cannot be run here —
    /// it needs a connector to switch — so its contract is pinned where it is
    /// written: the record is dropped on the success path, and only there.
    #[test]
    fn a_manual_hdr_toggle_takes_auto_hdr_ownership() {
        let source = include_str!("../apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("Request::OutputHdr { name, enabled } => {")
            .expect("the OutputHdr arm in apply.rs");
        let rest = &source[start..];
        let end = rest
            .find("\n        // Both go through")
            .expect("the end of the OutputHdr arm");
        let arm = &rest[..end];
        assert!(
            arm.contains("state.auto_hdr.remove(&name);"),
            "a successful manual toggle must drop the tracked auto-HDR entry"
        );
        let switch = arm.find("state.set_hdr(&name, want)").expect("the switch");
        let drop = arm
            .find("state.auto_hdr.remove(&name);")
            .expect("the ownership drop");
        assert!(
            switch < drop,
            "the entry is dropped only after the manual switch landed"
        );
    }

    /// The modeset re-read and the reactivation refresh are both the same call:
    /// ask the connector again and correct the cached flags from the answer.
    /// Neither can be run without a card, so both sites are pinned on the
    /// source, and the helper is pinned to ask both connector facts and to
    /// correct the cached flag where they disagree.
    #[test]
    fn a_modeset_and_a_reactivation_reread_the_connector() {
        let outputs = include_str!("outputs.rs");
        let outputs = outputs.split("#[cfg(test)]").next().unwrap_or(outputs);
        assert!(
            outputs.contains("self.refresh_hdr_after_modeset(&output.name());"),
            "a successful modeset must re-read the connector HDR state"
        );

        let recovery = include_str!("../recovery.rs");
        let recovery = recovery.split("#[cfg(test)]").next().unwrap_or(recovery);
        assert!(
            recovery.contains("self.refresh_connector_hdr(&name);"),
            "reactivation must refresh the cached HDR answers per output"
        );

        let controls = include_str!("output_controls.rs");
        let controls = controls.split("#[cfg(test)]").next().unwrap_or(controls);
        let start = controls
            .find("pub fn refresh_connector_hdr")
            .expect("refresh_connector_hdr in the source");
        let rest = &controls[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("crate::hdr::capable(device, connector)"),
            "the cached capability is refreshed from the connector"
        );
        assert!(
            body.contains("crate::hdr::states(device, connector, true)"),
            "the cached enabled flag is checked against the connector"
        );
        assert!(
            body.contains("surface.hdr_capable = capable;")
                && body.contains("if surface.hdr && !enabled"),
            "a flag the connector contradicts is corrected, not kept"
        );
    }

    /// Disabling or mirroring suspends auto-HDR ownership: the tracked entry
    /// is dropped and a re-decision armed, so re-enabling re-engages an
    /// unmoved fullscreen window. Both paths are pinned on the source.
    #[test]
    fn disabling_or_mirroring_suspends_auto_hdr_ownership() {
        let outputs = include_str!("outputs.rs");
        let outputs = outputs.split("#[cfg(test)]").next().unwrap_or(outputs);

        let disable = outputs
            .find("pub(crate) fn set_output_enabled(")
            .expect("set_output_enabled in outputs.rs");
        let disable_rest = &outputs[disable..];
        let disable_end = disable_rest
            .find("\n    pub(crate) fn ")
            .unwrap_or(disable_rest.len());
        let disable_body = &disable_rest[..disable_end];
        assert!(
            disable_body.contains("self.auto_hdr.remove(&output.name());")
                && disable_body.contains("self.auto_hdr_pending = true;"),
            "disabling must drop the tracked switch and arm the re-decision"
        );

        let mirror = outputs
            .find("pub fn configure_mirror(")
            .expect("configure_mirror in outputs.rs");
        let mirror_rest = &outputs[mirror..];
        let mirror_end = mirror_rest
            .find("\n    /// Promote")
            .unwrap_or(mirror_rest.len());
        let mirror_body = &mirror_rest[..mirror_end];
        assert!(
            mirror_body.contains("self.auto_hdr.remove(&sink_name);")
                && mirror_body.contains("self.auto_hdr_pending = true;"),
            "becoming a mirror sink must suspend the tracked switch"
        );
    }
}
