// SPDX-License-Identifier: GPL-3.0-or-later
//
// Output enumeration, modes, placement, adaptive sync and gamma.

use super::*;

/// What an output's ICC profile was when it was last applied: its bytes.
///
/// The record of what is installed, so a reload whose file did not change
/// skips the re-read's consequences — the re-parse and the cube re-bake —
/// instead of redoing them. Written only once the profile is fully applied
/// (ramp stored and, where the pipeline reads one, cube installed), so a
/// profile read while its bake was still in flight is not taken for the
/// installed one.
///
/// The bytes themselves rather than a path or a timestamp: a path cannot
/// say whether the file behind it changed, and a timestamp cannot say it
/// did not. A profile is at most 16 MiB (the cap in `load_output_icc`), and
/// keeping two copies per output is a few megabytes — against a bake that
/// costs seconds, off the loop but not free.
#[derive(Debug, Clone)]
pub struct IccLoaded {
    /// The resolved path the bytes were read from.
    pub path: String,
    /// The file's contents at load time.
    pub bytes: Vec<u8>,
}

impl PartialEq for IccLoaded {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.bytes == other.bytes
    }
}

/// A cube bake finished on its worker, answering on the channel
/// `attach_icc_bakes` installed.
///
/// `generation` is the bake generation the result was started under; it is
/// installed only while `icc_bakes` still expects that generation for the
/// output, so a result that lands after the profile was unloaded or
/// replaced is dropped rather than installed over the newer state.
pub struct IccBakeResult {
    pub name: String,
    pub generation: u64,
    pub cube: crate::icc::Cube,
    /// The installed profile this bake completes, recorded once the cube
    /// lands so the next reload can skip an unchanged file.
    pub loaded: IccLoaded,
}

/// Give `output` a `wl_output` global and record it as that name's only one,
/// withdrawing any global the name already had.
///
/// A free function over the two fields rather than a `&mut self` method
/// because `udev::scan_device` holds a borrow of `self.udev` for a whole
/// hotplug pass and cannot take `&mut self` again inside it; the two fields
/// this does touch are disjoint from that borrow.
///
/// Destroy before create, and in that order on purpose. A head can reach a
/// create while it still has a global — a mirror sinking and detaching again, a
/// re-enabled head, a connector that came back before its surface was dropped —
/// and creating over the top of one leaves the first advertised to every client
/// with nothing left that could withdraw it. Nothing may hold a `GlobalId` this
/// function replaced.
pub(crate) fn install_output_global(
    display_handle: &DisplayHandle,
    globals: &mut std::collections::HashMap<String, GlobalId>,
    output: &Output,
) {
    if let Some(previous) = globals.remove(&output.name()) {
        display_handle.remove_global::<ViewportState>(previous);
    }
    let global = output.create_global::<ViewportState>(display_handle);
    globals.insert(output.name(), global);
}

/// Withdraw `name`'s `wl_output` global, if it has one.
///
/// The one teardown every path takes — unplug, a head that became a mirror
/// sink, a GPU reset — so no path can leave a global recorded in one place and
/// removed in another.
pub(crate) fn remove_output_global(
    display_handle: &DisplayHandle,
    globals: &mut std::collections::HashMap<String, GlobalId>,
    name: &str,
) {
    if let Some(global) = globals.remove(name) {
        display_handle.remove_global::<ViewportState>(global);
    }
}

impl ViewportState {
    /// Every physical head, including disabled heads and mirror sinks that are
    /// deliberately absent from the logical `Space`.
    ///
    /// Both backends can be up at once — `output.test_add` brings the virtual
    /// one in beside the real monitors — so this is the union of what each
    /// has, not whichever one is found first. Returning after the udev pass
    /// lost every virtual output on a DRM session, and with them the head a
    /// switched-off virtual output is advertised as.
    pub fn physical_outputs(&self) -> Vec<Output> {
        let mut outputs: Vec<Output> = self.space.outputs().cloned().collect();
        if let Some(udev) = self.udev.as_ref() {
            for surface in udev.surfaces() {
                if !outputs.iter().any(|known| known == &surface.output) {
                    outputs.push(surface.output.clone());
                }
            }
        }
        if let Some(headless) = self.headless.as_ref() {
            for output in headless.outputs.values() {
                if !outputs.iter().any(|known| known == output) {
                    outputs.push(output.clone());
                }
            }
        }
        outputs
    }

    pub fn output_is_enabled(&self, output: &Output) -> bool {
        if let Some(surface) = self
            .udev
            .as_ref()
            .and_then(|udev| udev.surfaces().find(|surface| surface.output == *output))
        {
            return surface.enabled;
        }
        // A head the headless backend owns has its power in `disabled`, and
        // that answer is final. Written as a plain `||` over `Space` it also
        // answered for a head that had been switched off: as long as the head
        // was still mapped, `space.outputs().any(..)` said "enabled". That is
        // the count `has_surviving_mirror` must not make when the last screen
        // is about to be turned off — a disabled sink may not keep the desk
        // lit. `Space` is only the answer for a backend that keeps no power
        // state of its own (the nested one).
        if let Some(headless) = self.headless.as_ref() {
            if headless.outputs.contains_key(&output.name()) {
                return !headless.disabled.contains(&output.name());
            }
        }
        self.space.outputs().any(|other| other == output)
    }

    pub fn configured_vrr(&self, name: &str) -> viewport_ipc::event::VrrMode {
        self.output_vrr
            .get(name)
            .copied()
            .unwrap_or(if self.adaptive_sync {
                viewport_ipc::event::VrrMode::Always
            } else {
                viewport_ipc::event::VrrMode::Off
            })
    }

    pub fn desired_vrr(&self, target: &Output) -> bool {
        // The configured mode alone answers for these two, so no window is
        // looked at. That matters because this runs once per output per
        // frame: on the default `Off` desktop every window's whole surface
        // tree — popups and subsurfaces included — was locked and read
        // sixty times a second for a boolean that could not change the answer.
        if self.output_vrr.is_empty() {
            let configured = if self.adaptive_sync {
                viewport_ipc::event::VrrMode::Always
            } else {
                viewport_ipc::event::VrrMode::Off
            };
            return crate::output_topology::vrr_effective(configured, false, false);
        }
        let configured = self.configured_vrr(&target.name());
        if matches!(
            configured,
            viewport_ipc::event::VrrMode::Off | viewport_ipc::event::VrrMode::Always
        ) {
            return crate::output_topology::vrr_effective(configured, false, false);
        }

        let source = self.mirror_source(target);
        let geometry = self.space.output_geometry(&source);
        let mut fullscreen = false;
        let mut game_or_video = false;
        for view in self.views.iter().filter(|view| view.mapped && view.visible) {
            let Some(layout) = self.space.element_geometry(&view.window) else {
                continue;
            };
            if !geometry.is_some_and(|area| area.overlaps(layout)) {
                continue;
            }
            fullscreen |=
                view.is_fullscreen() && geometry.is_some_and(|area| layout.contains_rect(area));
            // The same answer the tree walk in `View::content_type` gives,
            // cached on the view when the commit that could change it arrived
            // (`notify_content_change`). Walking here instead locked every
            // node of every window on this output once per output per frame,
            // to re-read a value that only a commit can move.
            game_or_video |= matches!(view.content.as_str(), "game" | "video");
        }
        crate::output_topology::vrr_effective(configured, fullscreen, game_or_video)
    }

    /// Apply only when this physical target's desired state transitions.
    pub fn update_output_vrr(&mut self, output: &Output, wanted: bool) {
        let name = output.name();
        if self.output_vrr_wanted.get(&name) == Some(&wanted) {
            return;
        }
        let before = self
            .output_vrr_effective
            .get(&name)
            .copied()
            .unwrap_or(false);
        let Some(surface) = self.udev.as_mut().and_then(|udev| {
            udev.surfaces_mut()
                .find(|surface| surface.output == *output)
        }) else {
            self.output_vrr_wanted.insert(name.clone(), wanted);
            self.output_vrr_effective.insert(name, false);
            return;
        };
        // A refusal that was already asked under settles the question until
        // the backoff runs out: a panel that cannot do VRR is not helped by
        // being asked again at refresh rate, and the failed DRM call is
        // paid once per backoff instead of once per frame. The guard below
        // still refuses to record a refused request in `output_vrr_wanted`
        // (it would read as "already in force" and never ask again), so
        // the retry still happens — just on a clock. The backoff lives on
        // the surface, so a mode change, an enable toggle or a replugged
        // panel (each clears or rebuilds the surface) clears it with the
        // state that measured it.
        if surface
            .vrr_retry_at
            .is_some_and(|at| at > std::time::Instant::now())
        {
            return;
        }
        match surface
            .drm_output
            .with_compositor(|compositor| compositor.use_vrr(wanted))
        {
            Ok(()) => {
                let effective = surface
                    .drm_output
                    .with_compositor(|compositor| compositor.vrr_enabled());
                self.output_vrr_effective.insert(name.clone(), effective);
                self.output_vrr_wanted.insert(name.clone(), wanted);
                surface.vrr_refused = None;
                surface.vrr_retry_at = None;
                surface.clear_tearing_refusal();
                tracing::info!("{name}: VRR {}", if effective { "on" } else { "off" });
            }
            Err(e) => {
                // Deliberately not recorded in `output_vrr_wanted`: that map is
                // what the display *accepted*, and the guard at the top of this
                // function reads a hit there as "this request is already in
                // force". Writing the refused value made one unsupported or
                // transient `use_vrr` the last thing the session ever asked of
                // the panel — nothing reached the hardware, and nothing asked
                // again, so adaptive sync stayed wherever it happened to be.
                // Leaving the map alone means the request is asked again —
                // but on the backoff clock above, not next frame: a panel
                // that cannot do VRR at all paid a failed DRM call per output
                // per frame (this runs from the frame loop), and the backoff
                // is what heals it once whatever the commit was refused under
                // changes without paying that. Only the refusal is remembered,
                // so retrying does not write a line per attempt.
                surface.vrr_retry_at =
                    Some(std::time::Instant::now() + crate::udev::VRR_REFUSAL_BACKOFF);
                if surface.vrr_refused != Some(wanted) {
                    surface.vrr_refused = Some(wanted);
                    tracing::debug!("VRR unavailable on {name}: {e}");
                }
            }
        }
        if self
            .output_vrr_effective
            .get(&name)
            .copied()
            .unwrap_or(false)
            != before
        {
            self.notify_output_layout();
        }
    }

    pub fn mirror_source(&self, output: &Output) -> Output {
        self.output_mirrors
            .get(&output.name())
            .and_then(|name| self.any_output_by_name(name))
            .unwrap_or_else(|| output.clone())
    }

    fn output_gpu(&self, name: &str) -> Option<usize> {
        self.udev
            .as_ref()
            .and_then(|udev| {
                udev.outputs()
                    .find(|(_, surface)| surface.output.name() == name)
                    .map(|(id, _)| id.device)
            })
            .or_else(|| {
                self.headless
                    .as_ref()
                    .and_then(|h| h.outputs.contains_key(name).then_some(0))
            })
    }

    pub fn configure_mirror(&mut self, sink: &Output, source: Option<&str>) -> Result<(), String> {
        let sink_name = sink.name();
        // An empty source means detach, which is the same thing as having no
        // mapping. Comparing that against the mapping already in place is what
        // makes a reload that did not touch this head skip the teardown and
        // recreation of its wl_output global below.
        let source = source.filter(|name| !name.is_empty());
        if self.output_mirrors.get(&sink_name).map(String::as_str) == source {
            return Ok(());
        }
        let mut wanted = self.output_mirrors.clone();
        match source {
            Some(source) => {
                wanted.insert(sink_name.clone(), source.to_owned());
            }
            None => {
                wanted.remove(&sink_name);
            }
        }
        let present: std::collections::HashSet<_> = self
            .physical_outputs()
            .into_iter()
            .map(|o| o.name())
            .collect();
        crate::output_topology::validate(&wanted, &present, |name| self.output_gpu(name))?;

        if let Some(source_name) = source {
            let source_output = self
                .any_output_by_name(source_name)
                .ok_or_else(|| format!("mirror source {source_name} does not exist"))?;
            if !self.output_is_enabled(&source_output)
                || self.output_mirrors.contains_key(source_name)
            {
                return Err(format!(
                    "mirror source {source_name} is not an enabled logical output"
                ));
            }
            let sink_size = sink
                .current_mode()
                .map(|m| sink.current_transform().transform_size(m.size));
            let source_size = source_output
                .current_mode()
                .map(|m| source_output.current_transform().transform_size(m.size));
            if sink_size != source_size
                || sink.current_scale().fractional_scale()
                    != source_output.current_scale().fractional_scale()
            {
                return Err(format!("mirror requires matching transformed mode and scale ({} differs from {source_name})", sink_name));
            }
            self.space.unmap_output(sink);
            // A sink is no longer a logical output, so whatever automatic
            // HDR had switched it for is suspended: a release against a
            // mirror sink's connector is a commit against a head it does not
            // own. Detaching re-decides from scratch.
            self.auto_hdr.remove(&sink_name);
            self.auto_hdr_pending = true;
            // The sink is not a logical output any more, and the layout reports
            // an output active only while `active_output` names it and it is
            // not a mirror sink — so a name left here told every client the
            // session had no active output while that screen was in use.
            // `set_output_enabled` and `output_removed` repair this for the
            // heads they take out; a head that becomes a mirror sink is the
            // third way out of the space and has to do the same. The source is
            // what the sink shows now, so that is the head to name.
            if self.active_output.as_deref() == Some(sink_name.as_str()) {
                self.active_output = Some(source_name.to_owned());
            }
            self.drop_pending_copies_for(sink);
            self.drop_pending_screenshots_for(sink);
            self.drop_pending_capture_frames_for(sink);
            // The sink leaves the layout, so its `wl_output` goes with it: a
            // client that still sees the head names a screen that is no longer
            // a screen of its own. Asked of the one registry rather than of
            // whichever backend happens to own this head, which is what let a
            // global survive in the other map.
            remove_output_global(&self.display_handle, &mut self.output_globals, &sink_name);
        } else if self.output_mirrors.contains_key(&sink_name) && self.output_is_enabled(sink) {
            let source = self
                .output_mirrors
                .get(&sink_name)
                .and_then(|name| self.any_output_by_name(name));
            let location = source
                .as_ref()
                .and_then(|source| self.space.output_geometry(source))
                .map(|geo| (geo.loc.x.saturating_add(geo.size.w), geo.loc.y))
                .unwrap_or_default();
            self.map_output_at(sink, location);
            // A sink that already has a global keeps it: re-creating it would
            // send every client a `global` remove and a new `global` for a head
            // that never went away.
            if !self.output_globals.contains_key(&sink_name) {
                install_output_global(&self.display_handle, &mut self.output_globals, sink);
            }
        }
        self.output_mirrors = wanted;
        self.refresh_eis_regions();
        self.needs_render = true;
        Ok(())
    }

    /// Promote a surviving mirror sink if `name` was a mirror source, and move
    /// `active_output` off `name` if it pointed there.
    fn promote_mirrors_and_repair_active(&mut self, name: &str) {
        if self.output_mirrors.values().any(|source| source == name) {
            let old_position = self.output_memory.get(name).map(|m| (m.x, m.y));
            let enabled: std::collections::HashSet<String> = self
                .physical_outputs()
                .into_iter()
                .filter(|output| output.name() != name && self.output_is_enabled(output))
                .map(|output| output.name())
                .collect();
            let promoted = crate::output_topology::remove(&mut self.output_mirrors, name, &enabled);
            if let Some(output) = promoted
                .as_deref()
                .and_then(|name| self.any_output_by_name(name))
            {
                self.map_output_at(&output, old_position.unwrap_or_default());
                if !self.output_globals.contains_key(&output.name()) {
                    install_output_global(&self.display_handle, &mut self.output_globals, &output);
                }
                self.active_output = Some(output.name());
            }
        }

        // The active monitor may be the one that went. `output_for_new_view`
        // hands this name to every new window, so one left dangling aims them
        // at a monitor with nothing behind it. The DRM paths patch this at
        // their call sites; doing it here covers the headless one too.
        if self.active_output.as_deref() == Some(name) {
            self.active_output = self
                .space
                .outputs()
                .find(|output| output.name() != name)
                .map(|output| output.name());
        }
    }

    /// Repair topology after unplug. A surviving sink is promoted to the old
    /// source's logical position; other sinks follow it.
    pub fn output_removed(&mut self, name: &str) {
        // The head's `wl_output` goes with it, and this is where it goes: every
        // way a head leaves the desktop — an unplug, a GPU reset, a virtual
        // output unplugged — ends here, so one withdrawal covers all of them and
        // none can leave a global behind for a screen that is not there. It is
        // idempotent: a caller that already took it finds no entry, which is why
        // the backends no longer have to carry the id around to remove it later.
        remove_output_global(&self.display_handle, &mut self.output_globals, name);
        // Resolve the dead `Output` while the head's records still name it:
        // `promote_mirrors_and_repair_active` and the callers have already
        // unmapped the space, but the foreign list
        // keeps its own `Vec<Output>` per window, and it is the only place
        // that still knows which `Output` this name stood for. A window the
        // shell has not placed (or has put away) is skipped by
        // `sync_foreign_outputs`, so without this it keeps telling
        // late-binding managers it sits on an unplugged monitor — and the
        // dead `Output` stays retained by this state for the session.
        if let Some(output) = self.foreign_management_state.toplevel_outputs_by_name(name) {
            self.foreign_management_state.output_gone(&output);
        }
        // A monitor plugged back in is a new head as far as the first-request
        // rule is concerned; its old name must not make the first request a
        // no-op.
        self.output_configure_applied.remove(name);
        // The dead head's client controls go with it. A long-lived client — a
        // settings panel, wlsunset — holds its output-power and gamma controls
        // for the life of the session, and both maps used to be keyed by name
        // and reaped only on the client's own destroy: after unplug plus
        // replug the stale entries owned the name, and the output-power one
        // refused every new client for the new monitor while `changed` fed it
        // events about a screen it did not own. Reaped here, the head that
        // takes the name over starts clean.
        self.output_power_state.output_gone(name);
        self.gamma_state.output_gone(name);
        self.gamma_ramps.remove(name);
        self.gamma_vcgt.remove(name);
        if self.icc_cubes.remove(name).is_some() {
            self.needs_render = true;
        }
        // The profile record and any bake in flight go with the head, like
        // the ramp and cube above: a replugged panel on this name must not
        // be skipped as "unchanged" against the dead head's profile, and a
        // bake finishing now must not install a cube for a head that is gone.
        self.icc_loaded.remove(name);
        self.icc_bakes.remove(name);
        self.auto_hdr.remove(name);
        // The head's record goes with the head, and that record was the whole
        // of what stopped the switch being made again — but for a screen, not
        // for a window. A fullscreen HDR window that was on it is still
        // fullscreen, and the shell is about to lay it out on whichever
        // monitor takes the place: anonymously, without a `view.visible` and
        // without a `view.fullscreen`, so this is the last turn that knows
        // anything moved. Ask the loop whether a screen should follow it
        // into HDR; the layout that settles it asks again only if it lands on
        // a different box (see `view_layout`).
        self.auto_hdr_pending = true;
        // And the policy a client pinned on that panel. The per-head VRR mode
        // is a statement about the display that was on the connector, not
        // about the connector: the settings that legitimately outlive an
        // unplug are the remembered geometry and the file/overlay entry, and
        // the latter is re-applied when the head comes back. Left in this map,
        // the mode was inherited by whatever panel arrived on the same name —
        // the reload path that stops naming the key drops all three maps
        // together (`config_apply`), so an unplug doing less than a reload is
        // what kept one panel's policy on another panel's screen.
        self.output_vrr.remove(name);
        self.output_vrr_wanted.remove(name);
        if let Some(udev) = self.udev.as_mut() {
            for surface in udev.surfaces_mut() {
                if surface.output.name() == name {
                    surface.vrr_retry_at = None;
                }
            }
        }
        self.output_vrr_effective.remove(name);
        self.output_mirrors.remove(name);
        self.promote_mirrors_and_repair_active(name);
    }

    pub fn heads(&self) -> Vec<crate::output_management::Head> {
        // Enabled outputs are the ones in the space; a disabled one keeps its
        // CRTC but is unmapped, because the shell places windows from the
        // layout and a monitor that is off has no place in it.
        let mut heads: Vec<crate::output_management::Head> = self
            .physical_outputs()
            .into_iter()
            .filter(|output| {
                self.output_is_enabled(output) && !self.output_mirrors.contains_key(&output.name())
            })
            .map(|output| crate::output_management::Head {
                output: output.clone(),
                enabled: true,
                position: self
                    .space
                    .output_geometry(&output)
                    .map(|geometry| geometry.loc)
                    .unwrap_or_default(),
                vrr: self.configured_vrr(&output.name()),
            })
            .collect();

        // A head that is switched off is still a head. It keeps its
        // `wl_output` global, so wlr-randr and kanshi are looking at a screen
        // they would otherwise have no way to name: a client that is not told
        // about a disabled head cannot turn it back on, and the global it
        // still sees makes the output look finished to the protocol while it
        // is plainly still there. Read from the outputs that exist rather than
        // from one backend's surfaces, so a virtual output the shell switched
        // off is advertised the same way a DRM connector is — it is unmapped
        // from the space but keeps its global too.
        for output in self.physical_outputs() {
            if self.output_is_enabled(&output) || self.output_mirrors.contains_key(&output.name()) {
                continue;
            }
            heads.push(crate::output_management::Head {
                output,
                enabled: false,
                position: Point::default(),
                // A head that is off is not scanning anything out, whatever
                // policy it carries; the map still holds it for when it comes
                // back, and the protocol is told the truth about now.
                vrr: viewport_ipc::event::VrrMode::Off,
            });
        }
        heads
    }

    /// Tell every output-management client what the outputs are now.
    ///
    /// Deliberately not called from `notify_output_layout`: that fires when a
    /// layer surface changes the usable area, which is not an output change,
    /// and every call invalidates the configurations clients are holding.
    pub fn advertise_outputs(&mut self) {
        let heads = self.heads();
        let dh = self.display_handle.clone();
        self.output_management_state.advertise::<Self>(&dh, &heads);
    }

    /// Carry out — or check — what a client asked of the outputs.
    ///
    /// Everything is validated before anything is changed. A configuration is
    /// one operation to the client that sent it, and half of it applied is a
    /// layout nobody asked for: the monitor moved and the resolution refused.
    ///
    /// Which configurations are acceptable is
    /// `crate::output_management::validate_output_configuration`'s question,
    /// asked of the heads' facts rather than of the compositor, so what it
    /// decides can be tested without one. What is left here is reading the
    /// state into those facts and applying what the rule approved.
    pub fn apply_output_configuration(
        &mut self,
        changes: &[crate::output_management::HeadChange],
        test_only: bool,
    ) -> bool {
        use crate::output_management::{validate_output_configuration, HeadFacts};

        // Every output the compositor knows, not only the ones it advertises
        // or has in the layout: a configuration may name a head that is
        // switched off, and the rule has to see it before it can approve
        // turning it back on. A mirror sink is lit without being a head of its
        // own — it has no `wl_output` and no rectangle — so `enabled` and
        // `mirrored` are read as separate facts rather than one list of heads.
        let heads: Vec<HeadFacts> = self
            .physical_outputs()
            .into_iter()
            .map(|output| {
                HeadFacts::read(
                    &output,
                    self.output_is_enabled(&output),
                    self.output_mirrors.contains_key(&output.name()),
                    self.output_mirrors.get(&output.name()).cloned(),
                    self.space
                        .output_geometry(&output)
                        .map(|geometry| geometry.loc)
                        .unwrap_or_default(),
                )
            })
            .collect();

        if !validate_output_configuration(&heads, changes, &self.output_memory, self.udev.is_some())
        {
            return false;
        }

        if test_only {
            return true;
        }

        // Whether every mode asked for reached its CRTC. Positions,
        // transforms and scales cannot be refused once they have passed
        // validation; a mode can — the display or the driver always has the
        // last word — and a configuration half of which landed must not be
        // reported as landed. The changes that can apply still do, so the desk
        // is left as close to what was asked as the hardware allowed, and the
        // re-advertisement below tells the client where everything ended up.
        let mut programmed = true;
        for change in changes {
            let Some(output) = self.any_output_by_name(&change.name) else {
                continue;
            };
            if !change.enabled {
                self.set_output_enabled(&output, false);
                continue;
            }
            self.set_output_enabled(&output, true);

            if let Some(mode) = change.mode {
                if !self.set_output_mode(&output, mode) {
                    programmed = false;
                    // The CRTC is still scanning the old mode. Nothing else
                    // in this change may be described to clients as if the
                    // new shape had landed: a scale, transform, position or
                    // VRR policy applied on top of a refused mode would tell
                    // clients a layout the panel is not producing. The
                    // configuration has already failed; leave this head as it
                    // was and let the re-advertisement below say so.
                    continue;
                }
            }
            if change.transform.is_some() || change.scale.is_some() {
                let scale = change.scale.map(smithay::output::Scale::Fractional);
                output.change_current_state(None, change.transform, scale, None);
                self.output_reshaped(&output);
            }
            if let Some(position) = change.position {
                self.map_output_at(&output, (position.x, position.y));
            }
            if let Some(vrr) = change.vrr_policy() {
                self.output_vrr.insert(output.name(), vrr);
                self.output_vrr_wanted.remove(&output.name());
                if let Some(surface) = self
                    .udev
                    .as_mut()
                    .and_then(|udev| udev.surfaces_mut().find(|s| s.output == output))
                {
                    surface.vrr_retry_at = None;
                }
            }
            // `wlr-randr` and the display panel of a settings app arrange
            // monitors through here rather than through `output.configure`, and
            // an arrangement made with one of those is worth restoring too. A
            // change that named no position refreshes everything but the
            // position, for the reason `remember_output_shape` gives: the live
            // rectangle mid-scan is the backend's invented placement, not an
            // arrangement anybody asked for.
            let asked = change.position;
            if crate::state::names_a_position(asked.map(|p| p.x), asked.map(|p| p.y)) {
                self.remember_output(&output);
            } else {
                self.remember_output_shape(&output);
            }
        }

        // Put every window that should be on screen back in the space.
        //
        // A window is in the space because the shell placed it there, and the
        // shell places from the layout — so a monitor coming back leaves any
        // window that was on it in whatever state it was left in, and nothing
        // re-sends a rectangle for a window whose rectangle has not changed.
        // The shell keeps drawing its frame either way, which is what a
        // re-enabled output showing borders and no windows was.
        self.remap_placed_views();

        self.notify_output_layout();
        self.advertise_outputs();
        self.needs_render = true;
        programmed
    }

    /// Every view the shell has placed and not hidden belongs in the space.
    ///
    /// Idempotent: mapping an element that is already mapped at the same
    /// position is what `Space::map_element` does anyway, so this can be run
    /// after anything that may have taken windows out.
    pub fn remap_placed_views(&mut self) {
        let placed: Vec<(smithay::desktop::Window, (i32, i32))> = self
            .views
            .iter()
            .filter(|view| view.mapped && view.visible && view.placed)
            .map(|view| (view.window.clone(), (view.box_.x, view.box_.y)))
            .collect();
        let count = placed.len();
        for (window, location) in placed {
            self.space.map_element(window, location, false);
        }
        // Same as a layout: mapping restacks, so focus decides what is on top,
        // and the floats stay above whatever that is.
        if let Some(window) = self.views.get(self.focused).map(|view| view.window.clone()) {
            self.space.raise_element(&window, false);
        }
        self.restack();
        // Said out loud because "the windows did not come back" and "the
        // windows came back somewhere off screen" look identical from a chair
        // in front of the monitor.
        tracing::info!(
            "re-placed {count} view(s); the space holds {}",
            self.space.elements().count()
        );
        // A re-placement is a move between screens as far as a taskbar is
        // concerned — an output that went dark took its windows with it.
        self.sync_foreign_outputs();
    }

    /// Put an output at a position, in the layout and in what clients are told.
    ///
    /// `Space::map_output` alone moves the output for the compositor's own
    /// layout and leaves `wl_output.geometry` saying whatever it said before,
    /// which for every output here was the `(0, 0)` it was created at. A client
    /// asking where the monitors are then gets them all stacked on the origin.
    ///
    /// There is no xdg-output global to paper over it either, so `wl_output` is
    /// the only answer a client has. mpv reads it to work out which screen it is
    /// on and where to go fullscreen; with two monitors both claiming the origin
    /// it picks by the accident of enumeration order.
    pub fn map_output_at(&mut self, output: &Output, location: impl Into<Point<i32, Logical>>) {
        let location = location.into();
        self.space.map_output(output, location);
        output.change_current_state(None, None, None, Some(location));
        // And anything remote that was told where the monitors are. A libei
        // client points in the layout's own coordinates, which it was handed a
        // description of when its devices were made — see
        // `crate::libei::ViewportState::refresh_eis_regions`. This is the one
        // call every rearrangement goes through, and it costs nothing at all
        // when nobody is connected, which is nearly always.
        self.refresh_eis_regions();
    }

    /// Program a mode on the hardware, not only in the description of it.
    ///
    /// `change_current_state` alone moves what every client is told and leaves
    /// the CRTC scanning out what it was: the windows resize and the picture
    /// does not.
    ///
    /// This is the one path a mode takes to the hardware. Both
    /// `apply_output_configuration` and the shell's `output.configure` go
    /// through it; a second copy of this body is how the shell mode dropdown
    /// became a silent no-op on udev while `wlr-randr` worked.
    ///
    /// Whether the display took it. A refused modeset changes nothing on this
    /// side: the description is only moved once the CRTC is scanning the new
    /// mode, so what clients are told stays what the hardware is doing — and
    /// the caller can answer `failed` instead of telling a client a change
    /// landed while the panel scans the old mode.
    pub(crate) fn set_output_mode(&mut self, output: &Output, mode: smithay::output::Mode) -> bool {
        self.output_vrr_wanted.remove(&output.name());
        if let Some(surface) = self
            .udev
            .as_mut()
            .and_then(|udev| udev.surfaces_mut().find(|s| s.output == *output))
        {
            surface.vrr_retry_at = None;
        }
        if !self.program_output_mode(output, mode) {
            return false;
        }
        output.change_current_state(Some(mode), None, None, None);

        // A different mode is a different screen, so the layer map and the
        // damage history are as stale as they are after a rotation. Reached on
        // success only — which includes the nested backend, whose "programming"
        // is the host deciding the mode and still owes the re-arrange. A
        // refused modeset left the description untouched and so owes nothing;
        // running this on the failure path used to matter only because the
        // description had already been moved ahead of the hardware.
        self.output_reshaped(output);
        // A modeset rebuilds connector state from what this compositor passes
        // to it, and a driver may resolve a property to something else — the
        // cached HDR flag can outlive the state it describes. Re-read the
        // connector and correct the flag here, rather than leaving
        // `surface.hdr` converting for PQ on a panel the driver returned to
        // SDR.
        self.refresh_hdr_after_modeset(&output.name());
        true
    }

    /// Program `mode` on the CRTC, or leave it to a nested host.
    ///
    /// Split out of [`Self::set_output_mode`] so the description is moved only
    /// after the hardware has answered. The return is that answer: `false`
    /// means the CRTC is still scanning what it was, and it travels up to
    /// whoever asked — a `configuration.succeeded()` sent while the display
    /// refused left wlr-randr and kanshi believing a mode that was never on
    /// screen. Each early return below is a way nothing could be programmed,
    /// and says so rather than swallowing the difference.
    fn program_output_mode(&mut self, output: &Output, mode: smithay::output::Mode) -> bool {
        let Some(udev) = self.udev.as_mut() else {
            // Nested, where the mode is the host window's to decide: there is
            // nothing here that could refuse, so adopting it is the success it
            // is.
            return true;
        };
        let Some((id, connector)) = udev
            .outputs()
            .find(|(_, surface)| surface.output == *output)
            .map(|(crtc, surface)| (crtc, surface.connector))
        else {
            return false;
        };

        // The kernel takes a modeline from the connector's own list rather
        // than numbers, so the one it offered has to be found again.
        //
        // Asked of the device this output is on. A connector handle is
        // device-local, exactly as a crtc handle is, and `id` names the device
        // because that is what makes it meaningful — so looking one up on the
        // primary is asking the wrong card about a connector it does not have.
        // What that gives is either a lookup that fails, and a mode change
        // that silently does nothing, or a handle that happens to be valid
        // there too and describes a different monitor entirely.
        use smithay::reexports::drm::control::Device as _;
        let Some(gpu) = udev.devices.get_mut(id.device) else {
            return false;
        };
        let device = gpu.manager.device();
        let Ok(info) = device.get_connector(connector, false) else {
            return false;
        };
        let Some(drm_mode) = info
            .modes()
            .iter()
            .copied()
            .find(|candidate| smithay::output::Mode::from(*candidate) == mode)
        else {
            tracing::warn!("{}: the display no longer offers that mode", output.name());
            return false;
        };

        let Some(device) = udev.devices.get_mut(id.device) else {
            return false;
        };
        let Some(surface) = device.surfaces.get_mut(&id.crtc) else {
            return false;
        };
        // No render elements: this is a modeset, and the frame after it is
        // drawn by the ordinary loop. Passing the current ones would only
        // matter for keeping other outputs lit through a bandwidth
        // renegotiation, and they are redrawn a moment later anyway.
        let result = crate::with_gpu!(&mut device.renderer, |renderer| surface
            .drm_output
            .use_mode(
                drm_mode,
                renderer,
                &smithay::backend::drm::output::DrmOutputRenderElements::<
                    _,
                    crate::render::OutputElement<_>,
                >::new(),
            )
            .map_err(|e| e.to_string()));
        let programmed = match result {
            Ok(()) => {
                tracing::info!(
                    "{}: {}x{}@{}",
                    output.name(),
                    mode.size.w,
                    mode.size.h,
                    mode.refresh
                );
                // The mode is half of what a tearing refusal was measured
                // under, so the answer may have changed with it.
                surface.clear_tearing_refusal();
                true
            }
            Err(e) => {
                tracing::warn!("{}: the display refused the mode: {e}", output.name());
                false
            }
        };
        // A modeset invalidates what was queued for this output — the attempt
        // either landed or left the queued flip describing a state the
        // compositor no longer agrees with, and `pending` is cleared both ways.
        surface.pending = false;
        programmed
    }

    /// Turn one output on or off.
    ///
    /// The surface and its CRTC are kept either way, so coming back is a commit
    /// rather than a re-scan of the device. Off means the planes are cleared
    /// rather than painted black: a black frame still lights the panel.
    pub(crate) fn set_output_enabled(&mut self, output: &Output, enabled: bool) {
        if self.output_is_enabled(output) == enabled {
            return;
        }
        self.output_vrr_wanted.remove(&output.name());
        if let Some(surface) = self
            .udev
            .as_mut()
            .and_then(|udev| udev.surfaces_mut().find(|s| s.output == *output))
        {
            surface.vrr_retry_at = None;
        }

        if let Some(headless) = self.headless.as_mut() {
            if enabled {
                headless.disabled.remove(&output.name());
            } else {
                headless.disabled.insert(output.name());
            }
        }

        if enabled {
            // Back where it was, from the memory — an unmapped output has no
            // geometry of its own to read. Without an entry there it goes to
            // the right of everything, which is where a newly plugged monitor
            // goes too.
            let location = self
                .output_memory
                .get(&output.name())
                .map(|remembered| (remembered.x, remembered.y))
                .unwrap_or_else(|| {
                    let x = self
                        .space
                        .outputs()
                        .filter_map(|other| self.space.output_geometry(other))
                        .map(|geometry| geometry.loc.x.saturating_add(geometry.size.w))
                        .max()
                        .unwrap_or(0);
                    (x, 0)
                });
            if !self.output_mirrors.contains_key(&output.name()) {
                self.map_output_at(output, location);
            }
            // Whether a global has to be made is one question with one answer:
            // does the registry hold one for this name. Asked of each backend
            // in turn it was answered from half the state — the udev arm said
            // "this surface has none", the headless arm said "this map does not
            // know this name", and the second is true for every DRM head the
            // moment a virtual output exists. So a DRM head that came back with
            // its global already in place was given a second one over the top,
            // and the first was never withdrawn.
            if !self.output_globals.contains_key(&output.name())
                && !self.output_mirrors.contains_key(&output.name())
            {
                install_output_global(&self.display_handle, &mut self.output_globals, output);
            }
        } else {
            self.space.unmap_output(output);
            // Automatic HDR held whatever this screen was switched for. A
            // disabled output is not holding a fullscreen window any more,
            // and a release against its off connector is a commit against
            // nothing. Drop the record rather than leaving the next turn to
            // release it against a dead head; re-enabling re-decides from
            // scratch because the window is still where it was.
            self.auto_hdr.remove(&output.name());
            self.auto_hdr_pending = true;
            // Nothing will draw this screen while it is off, and screencopy
            // requests are served from the draw — so the ones waiting on it
            // are told now rather than left holding their buffers until the
            // housekeeping tick finds them. The tick still covers this; this
            // is just not making the client wait a second for the news.
            // Image-capture frames get the same answer for the same reason:
            // they too are served only from a draw of this head (or, for a
            // window, of a head it is still on — `drop_pending_capture_frames_for`
            // keeps those). Portal screenshots are dropped here too: a
            // request that named a head being turned off cannot be served
            // from its next draw until it is re-enabled, so it is answered
            // rather than left holding its buffer for the tick.
            self.drop_pending_copies_for(output);
            self.drop_pending_screenshots_for(output);
            self.drop_pending_capture_frames_for(output);
            self.promote_mirrors_and_repair_active(&output.name());
        }

        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let Some(surface) = udev
            .surfaces_mut()
            .find(|surface| surface.output == *output)
        else {
            return;
        };
        surface.enabled = enabled;
        surface.pending = false;
        if enabled {
            // The damage history describes a screen that has since been
            // cleared, so the next frame would redraw only what changed while
            // it was off — which for a still desktop is nothing, and the
            // monitor comes back showing the wallpaper with no windows on it.
            surface.drm_output.reset_buffers();
        }
        if !enabled {
            if let Err(e) = surface
                .drm_output
                .with_compositor(|compositor| compositor.clear())
            {
                tracing::warn!("could not switch {} off: {e}", output.name());
            }
        }
        tracing::info!("{} {}", output.name(), if enabled { "on" } else { "off" });
    }

    /// How many gamma entries this output's CRTC takes.
    ///
    /// `None` where there is no CRTC to ask — the nested backend, or a driver
    /// that offers no ramp — which tells a night-light client to skip this
    /// monitor rather than wait for a ramp that will never take.
    pub fn output_gamma_size(&mut self, output: &Output) -> Option<u32> {
        use smithay::reexports::drm::control::Device as _;

        // A sane upper bound, applied where the CRTC's number is read rather
        // than at every place that multiplies by it: past it there is no
        // ramp this output can programme (real LUTs are 1024/4096 entries),
        // and `None` is how a night-light client is told to skip the monitor
        // — the same answer as a CRTC with no gamma at all. Bounding it here
        // keeps the `size * 3 * 2` arithmetic in the client handler and in
        // `effective_ramp` inside a range no wrapped multiplication reaches.
        const MAX_GAMMA_ENTRIES: u32 = 1 << 16;
        let udev = self.udev.as_ref()?;
        let id = udev.id_of(output)?;
        let length = udev
            .devices
            .get(id.device)?
            .manager
            .device()
            .get_crtc(id.crtc)
            .ok()?
            .gamma_length();
        (length > 0 && length <= MAX_GAMMA_ENTRIES).then_some(length)
    }

    /// Put a ramp on an output, or take one off.
    ///
    /// The legacy ioctl rather than the atomic GAMMA_LUT property: it is one
    /// call that does not have to join the commit putting a frame on screen,
    /// and a gamma change that waited for a page flip would be a colour shift
    /// that only lands when something moves.
    ///
    /// A ramp the hardware refused is not kept as the output's ramp. The
    /// stored copy exists so a VT switch or a GPU recovery can put the
    /// client's curve back, and a curve the CRTC already turned down
    /// resurrecting days later — after the client that set it has been
    /// failed and forgotten — is a colour shift nobody asked for and
    /// nothing can explain. It is cleared here, where the refusal is known,
    /// so the next restore programmes only what this output still wears.
    pub fn set_output_gamma(&mut self, output: &Output, ramp: Option<&crate::gamma::Ramp>) -> bool {
        let name = output.name();
        match ramp {
            Some(ramp) => {
                self.gamma_ramps.insert(name.clone(), ramp.clone());
            }
            None => {
                self.gamma_ramps.remove(&name);
            }
        }
        let programmed = self.apply_effective_gamma(output);
        if !programmed {
            // The control that sent this ramp is being failed by the caller,
            // so nothing legitimate will ask for it again; keeping it would
            // only resurrect it on the next VT restore.
            self.gamma_ramps.remove(&name);
        }
        programmed
    }

    /// Program the ramp an output should actually wear.
    ///
    /// The client's ramp and the ICC calibration are not alternatives: a
    /// night-light client and a monitor profile both describe part of what
    /// reaches the eye, and dropping either is wrong in a way that is visible.
    /// With neither, the identity ramp — straight through, which is what a
    /// display nobody is looking after should show.
    pub fn apply_effective_gamma(&mut self, output: &Output) -> bool {
        let name = output.name();
        let Some(size) = self.output_gamma_size(output) else {
            if self.gamma_vcgt.contains_key(&name) || self.gamma_ramps.contains_key(&name) {
                // There is a ramp to wear and nowhere to program it — a
                // nested or virtual output, say. Saying so here, where the
                // caller asked for the ramp to land, beats the caller
                // having logged it as applied when nothing reached a CRTC.
                tracing::warn!(
                    "{name}: a gamma ramp is loaded but this output has no CRTC \
                     gamma to program it on"
                );
            }
            return false;
        };
        let effective = crate::gamma::effective_ramp(
            self.gamma_vcgt.get(&name),
            self.gamma_ramps.get(&name),
            size as usize,
        );
        // The idle dim scales whatever curve the output is wearing, so a dimmed
        // desk keeps its calibration and night-light tint. 1.0 is a no-op.
        let effective = crate::gamma::scaled(&effective, self.idle_dim);
        self.apply_gamma(output, &effective)
    }

    /// Re-apply the effective gamma to every output, so a change to the idle
    /// dim reaches all the panels at once (including mirror sinks outside `Space`).
    pub fn refresh_gamma_all(&mut self) {
        let outputs: Vec<Output> = self.physical_outputs();
        for output in outputs {
            self.apply_effective_gamma(&output);
        }
    }

    fn apply_gamma(&mut self, output: &Output, ramp: &crate::gamma::Ramp) -> bool {
        use smithay::reexports::drm::control::Device as _;

        let Some(udev) = self.udev.as_ref() else {
            return false;
        };
        let Some(id) = udev.id_of(output) else {
            return false;
        };
        let Some(device) = udev.devices.get(id.device) else {
            return false;
        };
        match device
            .manager
            .device()
            .set_gamma(id.crtc, &ramp.red, &ramp.green, &ramp.blue)
        {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("{}: the gamma ramp was refused: {e}", output.name());
                false
            }
        }
    }

    /// Withdraw an output's ICC calibration ramp and colour cube after the
    /// config stopped naming a profile for it.
    ///
    /// This is the reap beside the mirror/VRR ones in `load_config`: a
    /// reload that removes `outputs.<name>.icc`, or empties it (which the
    /// config loader normalizes to absent), leaves `apply_output_config`
    /// nothing to load — and without this the old ramp and cube would stay
    /// in force indefinitely, with nothing on any later reload to notice.
    /// The client's own ramp (`gamma_ramps`) is untouched: it is a night
    /// light's, not the profile's, and survives the profile going away just
    /// as it survives a profile arriving.
    pub fn clear_output_icc(&mut self, name: &str) {
        let had_ramp = self.gamma_vcgt.remove(name).is_some();
        let had_cube = self.icc_cubes.remove(name).is_some();
        let had_record = self.icc_loaded.remove(name).is_some();
        self.icc_bakes.remove(name);
        if had_ramp || had_cube || had_record {
            tracing::info!(
                "{name}: the ICC profile was removed from the config; \
                 withdrawing its calibration and colour cube"
            );
            // The pixels drawn through the old cube only come back out
            // through the plain pipeline on a frame, and the desk may
            // otherwise be still (see `load_output_icc`).
            self.needs_render = true;
            if let Some(output) = self.any_output_by_name(name) {
                // Reprogram with no calibration under the client's ramp (or
                // the identity), so the withdrawn ramp leaves the CRTC now
                // rather than on the next gamma change.
                self.apply_effective_gamma(&output);
            }
        }
    }

    /// Read an ICC profile and apply its calibration ramp to an output.
    ///
    /// Only the `vcgt` tag: it is a table, not a colour transform, and it is
    /// what a profiler stored for the video card to load. A profile without
    /// one — most camera and printer profiles, and a display profile made
    /// without calibration — says so and leaves the output as it was.
    ///
    /// The cube half is baked off the event loop: parsing the profile here
    /// is cheap (tag tables, curve samples), but baking the 33³ cube —
    /// above all the inverted-LUT Newton solve — can stall input and frames
    /// for seconds, with no runtime timeout to bound it. So the parsed
    /// transform goes to a worker thread that nothing here waits for, and its
    /// cube is installed when the worker answers (see `attach_icc_bakes`);
    /// until then the previous cube, if any, keeps rendering. A state with no
    /// channel attached (tests), or a machine that refuses the thread, bakes
    /// inline through the same install path: there is no one to hand the work
    /// to, and a profile that never lands is worse than one whose bake the
    /// loop pays for once.
    ///
    /// A profile whose bytes are the ones already installed is skipped
    /// whole: not re-parsed, not re-baked, and not re-uploaded. The record
    /// is written only once a load is fully applied, so a file read while
    /// its bake was still in flight is not mistaken for the installed one.
    pub fn load_output_icc(&mut self, name: &str, path: &str) {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        // 16 MiB is far above any legitimate display ICC profile (even a high-
        // resolution 3D LUT profile is a few megabytes) while stopping a FIFO,
        // `/dev/zero`, or huge file from stalling or OOMing the event loop.
        const MAX_ICC_BYTES: u64 = 16 * 1024 * 1024;

        let Some(output) = self.any_output_by_name(name) else {
            return;
        };
        // This load replaces whatever calibration the previous profile left
        // on the output. Every refusal below — a file that will not open,
        // stat or read, or is not a regular file / is oversized — clears the
        // stored ramp and cube first, exactly as a file that reads but does
        // not parse does (the `None` arms further down): a deleted profile
        // must not silently keep its calibration in force.
        let clear_stored = |state: &mut Self| {
            tracing::warn!("{name}: withdrawing the previous ICC calibration and colour cube");
            state.gamma_vcgt.remove(name);
            state.icc_loaded.remove(name);
            state.icc_bakes.remove(name);
            if state.icc_cubes.remove(name).is_some() {
                // The pixels drawn through the old cube have to come back
                // out through the plain pipeline (see the stale-cube
                // removal in the transform read below).
                state.needs_render = true;
            }
        };
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) => {
                tracing::warn!("{name}: could not open the ICC profile {path}: {e}");
                clear_stored(self);
                self.apply_effective_gamma(&output);
                return;
            }
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(e) => {
                tracing::warn!("{name}: could not stat the ICC profile {path}: {e}");
                clear_stored(self);
                self.apply_effective_gamma(&output);
                return;
            }
        };
        if !meta.is_file() {
            tracing::warn!("{name}: refusing non-regular ICC profile {path}");
            clear_stored(self);
            self.apply_effective_gamma(&output);
            return;
        }
        if meta.len() > MAX_ICC_BYTES {
            tracing::warn!(
                "{name}: refusing oversized ICC profile {path} ({} bytes > {MAX_ICC_BYTES})",
                meta.len()
            );
            clear_stored(self);
            self.apply_effective_gamma(&output);
            return;
        }
        let mut bytes = Vec::new();
        if let Err(e) = file.take(MAX_ICC_BYTES + 1).read_to_end(&mut bytes) {
            tracing::warn!("{name}: could not read the ICC profile {path}: {e}");
            clear_stored(self);
            self.apply_effective_gamma(&output);
            return;
        }
        if bytes.len() as u64 > MAX_ICC_BYTES {
            tracing::warn!(
                "{name}: refusing ICC profile {path} that grew past {MAX_ICC_BYTES} bytes"
            );
            clear_stored(self);
            self.apply_effective_gamma(&output);
            return;
        }

        // The profile already installed, byte for byte: nothing to do. A
        // reload reaches here for every output on every config change, and
        // re-reading the file is the cheap part — the re-parse, the cube
        // re-bake and the forced re-upload behind it are not. Compared on
        // the bytes rather than a path or a timestamp: a path cannot say
        // the file behind it did not change, and a timestamp cannot say it
        // did. A bake still in flight does not count here — `icc_loaded`
        // is written only when its cube lands — so a reload that races one
        // re-dispatches, superseding it by generation.
        let candidate = IccLoaded {
            path: path.to_owned(),
            bytes: bytes.clone(),
        };
        if self.icc_loaded.get(name) == Some(&candidate) {
            tracing::debug!("{name}: ICC profile {path} unchanged; keeping the installed one");
            return;
        }

        // The calibration ramp first, whatever the pipeline's state: it is a
        // KMS gamma ramp, not part of the colour pipeline — the one part of
        // ICC support that does not need a colour-management engine, as the
        // `icc` key's own doc states and as `docs/configuration.md` records
        // ("its calibration ramp still is, because that is a KMS gamma ramp
        // rather than part of the pipeline"). Reading it here also means a
        // profile that cannot be understood is still said out loud at load
        // time rather than on the frame somebody's colours come out wrong.
        match crate::icc::vcgt(&bytes) {
            Some(ramp) => {
                self.gamma_vcgt.insert(name.to_owned(), ramp.clone());
                // `apply_effective_gamma` below is what programs this ramp
                // into the CRTC, and it can do nothing on an output with no
                // gamma (nested, virtual): the entry count is logged as
                // loaded here, but it has only been *applied* when that
                // call lands. A `false` is "no CRTC gamma or the ioctl
                // refused" — the warn inside `apply_effective_gamma` (no
                // gamma at all) and the one in `apply_gamma` (refused)
                // name which; this line keeps the count honest about it.
                if !self.apply_effective_gamma(&output) {
                    tracing::warn!(
                        "{name}: {} ICC calibration entries loaded from {path} but \
                         could not be programmed on this output",
                        ramp.red.len()
                    );
                }
            }
            None => {
                tracing::warn!("{name}: {path} has no usable vcgt tag; no calibration applied");
                self.gamma_vcgt.remove(name);
            }
        }
        if !self.cm_enabled {
            // The pipeline is off: the calibration ramp above has just been
            // applied — it is a KMS gamma ramp, not part of the pipeline —
            // but the cube it is composed with is not, so the transform is
            // not read. The ramp is the whole of what this profile applies
            // here, so it is fully applied and recorded as such.
            tracing::debug!(
                "{name}: colour management is off; the profile's transform is not used"
            );
            self.icc_loaded.insert(name.to_owned(), candidate);
            self.apply_effective_gamma(&output);
            return;
        }
        // The transform the screen needs, as opposed to the calibration ramp
        // above: a matrix-and-curve or LUT profile says how the display
        // renders, and the renderer samples the baked cube. Parsed here — tag
        // tables and curve samples, no cube yet — and baked on a worker, where
        // the 33³ inverted solve cannot stall the loop. The worker is detached:
        // it answers on the channel `attach_icc_bakes` installed, and the cube
        // is installed by `install_icc_cube` on this thread when that answer
        // arrives. Nothing here waits for the bake; until it lands the previous
        // cube, if any, keeps rendering.
        match crate::icc::ParsedTransform::for_profile(&bytes) {
            Some(parsed) => {
                let grey = parsed.map([0.5, 0.5, 0.5]);
                // A fresh generation supersedes any bake still in flight for
                // this output; its result will be dropped on arrival.
                let generation = self.begin_icc_bake(name);
                tracing::info!(
                    "{name}: ICC colour transform baking off the event loop — \
                     sRGB grey becomes {:.3}, {:.3}, {:.3}",
                    grey[0],
                    grey[1],
                    grey[2],
                );
                let sender = self.icc_bake_sender.clone();
                let has_channel = sender.is_some();
                let sent = sender.is_some_and(|sender| {
                    let bake_name = name.to_owned();
                    let bake_candidate = candidate.clone();
                    // `Builder` rather than `thread::spawn`, which panics when
                    // the OS refuses the thread. The cube is a few hundred
                    // kilobytes and the bake is seconds of arithmetic, so a
                    // refused spawn is handled by baking it right here below
                    // rather than by taking the compositor down.
                    std::thread::Builder::new()
                        .name(format!("icc-bake-{name}"))
                        .spawn(move || {
                            let transform = parsed.bake();
                            let cube = transform.lut().to_vec();
                            let _ = sender.send(IccBakeResult {
                                name: bake_name,
                                generation,
                                cube: crate::icc::Cube {
                                    // The token is minted on install, on the loop
                                    // thread that owns the counter.
                                    token: 0,
                                    samples: std::sync::Arc::new(cube),
                                },
                                loaded: bake_candidate,
                            });
                        })
                        .is_ok()
                });
                if !sent {
                    // No channel attached — a test-built state with no loop
                    // running — or a machine that would not give us a thread.
                    // Bake inline and install through the same path a worker
                    // result takes: there is no one to hand it to, and a profile
                    // that never lands is a wrong colour nobody asked for. The
                    // parse is gone with the closure, so the second half below
                    // re-reads it; tag tables and curve samples are the cheap
                    // part of the load.
                    if has_channel {
                        tracing::warn!(
                            "{name}: could not start the ICC cube bake; baking it on the event loop"
                        );
                    } else {
                        tracing::debug!("{name}: no ICC bake channel; baking the cube inline");
                    }
                    if let Some(parsed) = crate::icc::ParsedTransform::for_profile(&bytes) {
                        let cube = parsed.bake().lut().to_vec();
                        self.install_icc_cube(IccBakeResult {
                            name: name.to_owned(),
                            generation,
                            cube: crate::icc::Cube {
                                token: 0,
                                samples: std::sync::Arc::new(cube),
                            },
                            loaded: candidate,
                        });
                    }
                }
            }
            None => {
                tracing::debug!(
                    "{name}: {path} describes no RGB display transform — neither a \
                     matrix-and-curve nor a readable LUT; only its calibration is used"
                );
                if self.icc_cubes.remove(name).is_some() {
                    // Same reason as the install above: the pixels that were
                    // drawn through the old cube have to come back out
                    // through the plain pipeline, and nothing else redraws
                    // them on an otherwise still desk.
                    self.needs_render = true;
                }
                // No cube to wait for: the calibration ramp above is the
                // whole profile, fully applied, and recorded as such so the
                // next reload skips it.
                self.icc_loaded.insert(name.to_owned(), candidate);
            }
        }
        self.apply_effective_gamma(&output);
    }

    /// Start a bake for `name` and record the generation it runs under.
    ///
    /// The number comes from a counter that only counts up, never from the
    /// entry being replaced. Deriving it from the map (`get(name) + 1`) meant
    /// the sequence load A (1) → unload → load B (1) handed B's bake the same
    /// number A's was started under, so A's result matched B's expectation and
    /// installed a cube baked from a profile that no longer applied. Removal
    /// still tombstones the output — an entry is present only while a bake is
    /// expected, and a result whose generation is not recorded is dropped — but
    /// the numbers may not be reused, because the tombstone is only as good as
    /// the certainty that no later load mints the number a stale result still
    /// carries.
    fn begin_icc_bake(&mut self, name: &str) -> u64 {
        let generation = self.next_icc_bake_generation;
        self.next_icc_bake_generation = self.next_icc_bake_generation.saturating_add(1);
        self.icc_bakes.insert(name.to_owned(), generation);
        generation
    }

    /// Take an output's ICC profile off: calibration ramp, cube, and the
    /// record of what was loaded.
    ///
    /// The unload half of `load_output_icc`, for a reload that removed the
    /// `icc` key (in `apply_output_config`) or stopped naming the head (in
    /// `apply_config`). Leaving the ramp and the cube in place would keep a
    /// calibration the configuration no longer asks for — and `restore_gamma`
    /// would re-apply it after every VT switch, with nothing in the file left
    /// to say why. The ramp comes off and the effective ramp is re-programmed
    /// at once, so the screen is right now rather than at the next restore;
    /// the cube goes with a frame marked, for the same reason its removal in
    /// `load_output_icc` marks one.
    ///
    /// The bake generation still rises: the entry is dropped, so nothing
    /// installs, and the next bake draws a number from a counter that never
    /// repeats one — so a worker result that lands after this unload cannot
    /// match any later load's expectation and is dropped.
    pub fn unload_output_icc(&mut self, name: &str) {
        let had_ramp = self.gamma_vcgt.remove(name).is_some();
        let had_cube = self.icc_cubes.remove(name).is_some();
        let had_record = self.icc_loaded.remove(name).is_some();
        self.icc_bakes.remove(name);
        if !had_ramp && !had_cube && !had_record {
            return;
        }
        if had_cube {
            // The pixels drawn through the old cube have to come back out
            // through the plain pipeline, and nothing else redraws them on
            // an otherwise still desk.
            self.needs_render = true;
        }
        if let Some(output) = self.any_output_by_name(name) {
            self.apply_effective_gamma(&output);
        }
    }

    /// Wire the cube-bake channel into the loop: a worker thread bakes,
    /// this thread installs.
    ///
    /// The channel is created here rather than in `main` so the worker's
    /// whole shape — spawn, bake, answer — lives with the load path that
    /// uses it. Each bake is its own one-shot thread (a reload is not a
    /// hot path, and a long-lived worker would need a command channel of
    /// its own), and the load path does not join it: the result arrives as a
    /// channel message, is dispatched by the source below on the loop thread,
    /// and is installed only if `icc_bakes` still expects the generation it
    /// was started under.
    pub fn attach_icc_bakes(&mut self) {
        use smithay::reexports::calloop::channel::{channel, Event};
        let (sender, source) = channel();
        self.icc_bake_sender = Some(sender);
        if let Err(e) = self.loop_handle.insert_source(source, |event, _, state| {
            let Event::Msg(result) = event else {
                return;
            };
            state.install_icc_cube(result);
        }) {
            tracing::warn!("could not insert the ICC bake source: {e}");
            self.icc_bake_sender = None;
        }
    }

    /// Install a finished cube bake, if it is still the bake this output is
    /// waiting for.
    ///
    /// The generation check is the whole guard: a result whose generation
    /// no longer matches `icc_bakes` was superseded by a newer load or by
    /// `unload_output_icc`, and installing it would put a profile back that
    /// the configuration has since replaced or removed. The token is minted
    /// here, on the thread that owns the counter, so a dropped result never
    /// burns one.
    fn install_icc_cube(&mut self, result: IccBakeResult) {
        if self.icc_bakes.get(&result.name).copied() != Some(result.generation) {
            tracing::debug!("{}: a stale ICC cube bake was dropped", result.name);
            return;
        }
        self.icc_bakes.remove(&result.name);
        let token = self.next_icc_cube_token;
        self.next_icc_cube_token = self.next_icc_cube_token.saturating_add(1);
        let entries = result.cube.samples.len();
        self.icc_cubes.insert(
            result.name.clone(),
            crate::icc::Cube {
                token,
                samples: result.cube.samples,
            },
        );
        // The cube reaches the screen only through a frame, while the
        // calibration ramp was programmed into the CRTC when the load began:
        // both halves must not sit in visible disagreement on a still desk.
        self.needs_render = true;
        tracing::info!(
            "{}: ICC colour transform ready — {entries} cube entries",
            result.name
        );
        // Recorded only now, with the cube installed: this is the point the
        // profile is fully applied, and the point an unchanged reload may
        // skip it.
        self.icc_loaded.insert(result.name, result.loaded);
    }

    /// Put every ramp back after a VT switch.
    ///
    /// The kernel resets gamma when the session is handed over, and the client
    /// that set it has no way to know that happened — so coming back from
    /// another VT would drop the screen out of night mode until the next time
    /// wlsunset happened to recalculate.
    pub fn restore_gamma(&mut self) {
        // The union of both maps: an output with a calibration and no client
        // still has a ramp to put back, and one with a client and no
        // calibration has the client's.
        let names: Vec<String> = self
            .gamma_ramps
            .keys()
            .chain(self.gamma_vcgt.keys())
            .cloned()
            .collect();
        for name in names {
            let Some(output) = self.any_output_by_name(&name) else {
                continue;
            };
            self.apply_effective_gamma(&output);
        }
    }
}

#[cfg(test)]
mod output_mode_tests {
    use crate::ViewportState;
    /// The active head follows its screen into a mirror.
    ///
    /// A sink that mirrors leaves the logical `Space`, and the layout reports
    /// an output active only while `active_output` names it *and* it is not a
    /// mirror sink — so a name left on the sink made `output.layout` say the
    /// session had no active output at all while that screen was the one in
    /// use. The sink shows the source's content now, so the source is the head
    /// to name.
    #[test]
    fn mirroring_the_active_head_repoints_the_active_output() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        // No control socket: a `temp_dir()` path is rejected once the joined
        // staging path outgrows `sun_path` (107 bytes), which a deep scratch
        // directory does.
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let source = crate::headless::add(&mut state).expect("source output");
        let sink = crate::headless::add(&mut state).expect("sink output");

        // The shell says the user is on the second head, and the second head is
        // then turned into a mirror of the first.
        state.active_output = Some(sink.clone());
        let sink_output = state.any_output_by_name(&sink).expect("sink output");
        state
            .configure_mirror(&sink_output, Some(&source))
            .expect("a mirror of two identical headless outputs");

        assert_eq!(
            state.active_output,
            Some(source.clone()),
            "the head the shell is on left the space, so active_output has to \
             name what that screen mirrors"
        );
        let active: Vec<String> = state
            .output_infos(None)
            .into_iter()
            .filter(|info| info.active)
            .map(|info| info.name)
            .collect();
        assert_eq!(
            active,
            vec![source],
            "the layout must name exactly the screen the sink mirrors, not no \
             screen at all"
        );
    }

    /// A head the headless backend has switched off is not a lit screen, even
    /// while it is still in the `Space`.
    ///
    /// `output_is_enabled` answers from the backend that owns the head first
    /// and falls back to `Space` only for a backend that keeps no power state
    /// of its own (the nested one). Written as one disjunction, the fallback
    /// also answered for a headless head in `headless.disabled`: the head was
    /// still mapped, so `space.outputs().any(..)` reported it enabled. That is
    /// the count `has_surviving_mirror` must not make when the last screen is
    /// about to be turned off — a disabled sink may not keep the desk lit.
    #[test]
    fn a_headless_head_that_is_off_is_not_enabled_because_it_is_still_mapped() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("a virtual head");
        let output = state.any_output_by_name(&name).expect("the head");

        assert!(
            state.output_is_enabled(&output),
            "a mapped head that was never switched off is enabled"
        );
        // The state `set_output_enabled(false)` writes. The head is left in
        // the `Space` on purpose: that is the state the old fallback
        // misanswered, and the invariant has to hold without relying on every
        // caller unmapping first.
        state
            .headless
            .as_mut()
            .expect("headless")
            .disabled
            .insert(name.clone());
        assert!(
            state.space.outputs().any(|mapped| mapped == &output),
            "the head has to still be in the Space to exercise the fallback"
        );
        assert!(
            !state.output_is_enabled(&output),
            "a head in headless.disabled was reported enabled because it was \
             still in the Space, so a disabled sink could keep the desk lit"
        );
    }

    /// `wlr-output-management` arrives the same way `output.configure` does:
    /// a change that names no position is about the mode, the scale, the
    /// rotation or the power, and must not overwrite the remembered rectangle
    /// with the placement the scan invented while bringing a monitor up.
    #[test]
    fn a_configuration_without_a_position_keeps_the_remembered_one() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            source.contains("names_a_position(asked.map(|p| p.x), asked.map(|p| p.y))"),
            "the write has to ask whether the change named a position"
        );
        assert!(
            source.contains("remember_output_shape(&output)"),
            "a change without a position must keep the remembered rectangle"
        );
    }
    /// The promise a refused modeset used to break: a client must never be
    /// told a change landed while the CRTC refused it. Programming cannot run
    /// without a DRM rig in a unit test, so — as the blank-path guard in
    /// `output_control_tests` and the one in `apply.rs` do — the wiring is
    /// checked against the source it is written in.
    #[test]
    fn a_refused_modeset_fails_the_configuration_instead_of_reporting_success() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        // The description moves only after the hardware has answered, and the
        // answer travels up out of `set_output_mode`.
        let start = source
            .find("pub(crate) fn set_output_mode(")
            .expect("set_output_mode in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    /// Program").unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("-> bool"),
            "set_output_mode has to report whether the display took the mode"
        );
        assert!(
            body.contains("if !self.program_output_mode(output, mode)"),
            "the description must not move before the CRTC has answered"
        );

        // And `apply_output_configuration` hands that answer to
        // `configuration.failed()` instead of succeeding unconditionally.
        let start = source
            .find("pub fn apply_output_configuration(")
            .expect("apply_output_configuration in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("programmed = false"),
            "a refused mode has to fail the configuration the client is answered about"
        );
        assert!(
            body.contains("\n        programmed\n    }"),
            "apply_output_configuration must return the programming result, not unconditional success"
        );
        // And nothing else in that change may be applied on top of a refused
        // mode: the scale/transform, position and VRR lines below the modeset
        // would describe a shape the CRTC is not scanning. The refused arm
        // has to leave the change before any of them runs.
        let refused = &body[body
            .find("if !self.set_output_mode(&output, mode)")
            .expect("the modeset refusal in apply_output_configuration")..];
        assert!(
            refused.contains("continue;")
                && refused.find("continue;").unwrap()
                    < refused
                        .find("change.transform")
                        .expect("the transform application in apply_output_configuration"),
            "a refused mode must stop the rest of that change (scale/transform, \
             position, VRR) instead of describing a layout the panel is not producing"
        );
    }

    /// The other half of the stale-control bug: `output_removed` cleaned the
    /// vrr and configure maps but not the client controls, and both control
    /// maps used to be keyed by name. Reaped here is what makes a replugged
    /// head a fresh one as far as output-power and gamma clients are concerned.
    ///
    /// The per-head VRR policy belongs to the same list. It is a decision made
    /// about the panel that was on the connector, not about the connector: the
    /// memory that survives an unplug is the one the config file and the
    /// settings overlay keep (`RememberedOutput` has no vrr field, and a file
    /// entry is re-applied when the head arrives), so a policy left in
    /// `output_vrr` after unplug is inherited by whichever panel comes up on
    /// that name next. A reload that stops naming the key drops all three maps
    /// together; an unplug has to do the same.
    #[test]
    fn head_removal_reaps_the_dead_heads_client_controls() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn output_removed(")
            .expect("output_removed in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = strip_line_comments(&rest[..end]);
        assert!(
            body.contains("output_power_state.output_gone(name)"),
            "output_removed must drop the head's output-power control"
        );
        assert!(
            body.contains("gamma_state.output_gone(name)"),
            "output_removed must drop the head's gamma control"
        );
        assert!(
            body.contains("self.output_vrr.remove(name)"),
            "output_removed must drop the client-set VRR policy: a different \
             panel on the same connector would otherwise inherit it"
        );
        assert!(
            body.contains("self.output_vrr_wanted.remove(name)")
                && body.contains("self.output_vrr_effective.remove(name)"),
            "output_removed must drop the VRR bookkeeping for the name too"
        );
        assert!(
            body.contains("self.gamma_ramps.remove(name)")
                && body.contains("self.gamma_vcgt.remove(name)")
                && body.contains("self.icc_cubes.remove(name)"),
            "output_removed must drop the dead head's client gamma ramp, its ICC \
             calibration ramp and its colour cube: a replugged panel under the \
             same name must not inherit the previous panel's calibration"
        );
    }

    /// Removing a head drops its auto-HDR record, and that record was the only
    /// thing that kept the switch from being made again — for a screen. A
    /// fullscreen HDR window the head was showing is still fullscreen, and the
    /// shell re-lays it onto whichever monitor takes the place, with no
    /// `view.visible` and no `view.fullscreen` to mark the move. Dropping the
    /// entry without arming the re-decision left it in SDR on the new monitor
    /// for good, so the removal asks for the same turn the layout does.
    #[test]
    fn head_removal_asks_for_the_hdr_re_decision_it_invalidated() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn output_removed(")
            .expect("output_removed in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("self.auto_hdr.remove(name);"),
            "the dead head's record still goes with it"
        );
        assert!(
            body.contains("self.auto_hdr_pending = true;"),
            "a head going takes the record of the switch made for it, so the \
             fullscreen window it was showing has to be re-decided"
        );
    }

    /// The calibration ramp is not part of the colour pipeline: it is a KMS
    /// gamma ramp, and the `icc` key's own contract says it applies "whether
    /// the pipeline is on or off" (`docs/configuration.md`: "its calibration
    /// ramp still is, because that is a KMS gamma ramp rather than part of
    /// the pipeline"). The contract is read *and stored* above the gate that
    /// skips the transform when colour management is off: reading the tag and
    /// keeping the ramp only on the pipeline's side of the gate would leave a
    /// profile loaded with the pipeline off applying no calibration at all,
    /// which is exactly the case the documentation calls out. Neither a
    /// profile load nor a `ViewportState` can be built in a unit test, so the
    /// order is pinned on the source — comments stripped, because a doc
    /// comment quoting either line must not satisfy it.
    #[test]
    fn the_calibration_ramp_is_stored_before_the_pipeline_gate() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn load_output_icc(")
            .expect("load_output_icc in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = strip_line_comments(&rest[..end]);

        let vcgt = body
            .find("crate::icc::vcgt(&bytes)")
            .expect("a vcgt read in load_output_icc");
        let store = body
            .find("self.gamma_vcgt.insert(")
            .expect("the vcgt store in load_output_icc");
        let gate = body
            .find("if !self.cm_enabled")
            .expect("the colour-pipeline gate in load_output_icc");
        assert!(
            vcgt < store,
            "the vcgt tag is parsed but the ramp it returns is never stored"
        );
        assert!(
            store < gate,
            "the vcgt store sits behind the colour-pipeline gate, so a profile \
             loaded with the pipeline off applies no calibration"
        );
        assert!(
            !body[..store].contains("cm_enabled"),
            "the vcgt store is nested in a colour-management condition, so the \
             ramp is only kept when the pipeline is on"
        );
        // And the gate's own exit programmes the ramp it just stored, so
        // leaving early does not leave the calibration dormant.
        let gated = &body[gate..];
        let transform = gated
            .find("match crate::icc::ParsedTransform")
            .expect("the transform read after the gate");
        assert!(
            gated[..transform].contains("self.apply_effective_gamma(&output)"),
            "leaving the gate early must still programme the freshly stored ramp"
        );
    }

    /// A cube change reaches the screen only through a frame, while the ramp
    /// half of the same profile is programmed into the CRTC and shows at
    /// once. Every cube change has to mark one:
    ///
    /// - installing a cube — `install_icc_cube`, where a finished worker bake
    ///   lands and where the inline fallback's install goes too, so the mark
    ///   is written once and not copied beside it;
    /// - removing one when a reload's profile stops describing a transform
    ///   (the guarded removal in `load_output_icc`);
    /// - removing one when the profile file itself cannot be opened or
    ///   read (the `clear_stored` closure in `load_output_icc`, which
    ///   withdraws the whole previous profile);
    /// - removing one in `unload_output_icc`, when the key goes away.
    ///
    /// The removals are the halves that are easy to miss — skip one and the
    /// renderer keeps sampling the old cube, and on a still desk nothing
    /// else draws, so the desk keeps the old profile's pixels indefinitely.
    /// Pinning each, rather than "there is a mark somewhere in the function",
    /// is what makes any half a failing test on its own.
    /// Comments are stripped: prose quoting the assignment is not the code.
    #[test]
    fn a_cube_change_marks_a_frame() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        // The installs and the two removals inside load_output_icc.
        let start = source
            .find("pub fn load_output_icc(")
            .expect("load_output_icc in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = strip_line_comments(&rest[..end]);

        // A worker's result and the inline fallback take the same install path,
        // so the frame mark is written once, in `install_icc_cube`. A second
        // insert here would be a second place to forget it.
        assert!(
            body.contains("self.install_icc_cube(IccBakeResult {"),
            "the inline fallback must install through the one path that marks \
             a frame"
        );
        assert!(
            !body.contains("self.icc_cubes.insert("),
            "load_output_icc must not install a cube itself: the mark that puts \
             it on screen lives in install_icc_cube"
        );
        let guard = body
            .find("if self.icc_cubes.remove(name).is_some()")
            .expect("the guarded stale-cube removal in load_output_icc");
        let cleared = body
            .find("if state.icc_cubes.remove(name).is_some()")
            .expect("the guarded stale-cube removal on a failed profile load");
        assert!(
            block_at(&body, guard).contains("self.needs_render = true;"),
            "removing a stale cube must mark a frame too, or a still desk keeps \
             the old profile's pixels"
        );
        assert!(
            block_at(&body, cleared).contains("state.needs_render = true;"),
            "withdrawing a cube when the profile file fails to load must mark \
             a frame too, or a still desk keeps the deleted profile's pixels"
        );
        assert_eq!(
            body.matches("needs_render = true;").count(),
            2,
            "the two removals are the cube changes this function makes; the \
             install's mark is in install_icc_cube, and a mark anywhere else is \
             a frame nothing asked for"
        );

        // The worker install.
        let start = source
            .find("fn install_icc_cube(")
            .expect("install_icc_cube in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let install = strip_line_comments(&rest[..end]);
        assert!(
            install.contains("self.needs_render = true;"),
            "installing a baked cube must mark a frame, or the new profile \
             never reaches a still desk"
        );

        // The unload.
        let start = source
            .find("pub fn unload_output_icc(")
            .expect("unload_output_icc in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let unload = strip_line_comments(&rest[..end]);
        assert!(
            unload.contains("self.needs_render = true;"),
            "unloading a cube must mark a frame too, or a still desk keeps \
             sampling the cube of a profile the file no longer names"
        );
    }

    /// A reload that cannot open, stat or read the profile file it names
    /// must leave the output with no calibration at all — the ramp withdrawn
    /// and reprogrammed, the cube dropped — exactly as a file that reads but
    /// does not parse does. Before this, those early returns kept the
    /// previous ramp and cube, so deleting the profile file silently kept
    /// its calibration in force. Every early exit from `load_output_icc`
    /// before the tag reads is one of the six refusal shapes; each has to
    /// withdraw the stored profile and reprogram the (now calibration-free)
    /// effective ramp, and the withdrawal itself has to clear both halves.
    /// Pinned on the source, comments stripped: a `ViewportState` cannot be
    /// built in a unit test, and prose quoting the calls is not the code.
    #[test]
    fn a_failed_profile_load_withdraws_the_stored_calibration() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn load_output_icc(")
            .expect("load_output_icc in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = strip_line_comments(&rest[..end]);

        // The withdrawal itself: both halves, under the one closure every
        // refusal path calls.
        let clear = block_at(
            &body,
            body.find("let clear_stored = |state: &mut Self|")
                .expect("the stored-profile withdrawal in load_output_icc"),
        );
        assert!(
            clear.contains("state.gamma_vcgt.remove(name);"),
            "a failed load must drop the stored calibration ramp"
        );
        assert!(
            clear.contains("state.icc_cubes.remove(name)"),
            "a failed load must drop the stored colour cube"
        );

        // Every early exit before the bytes are read withdraws first, then
        // reprograms what's left (the client's ramp over no calibration) —
        // except the two exits that name no failed profile: the
        // no-such-output guard at the top and the unchanged-profile skip
        // once the bytes are in (the installed profile stands there, so
        // withdrawing it would tear down the very calibration that a
        // reload just confirmed. Eight exits before the tag reads; six
        // carry a `clear_stored` beside them.
        let vcgt_at = body
            .find("crate::icc::vcgt(&bytes)")
            .expect("the vcgt read in load_output_icc");
        let before_reads = &body[..vcgt_at];
        let exits = before_reads.matches("return;").count();
        assert_eq!(
            exits, 8,
            "the no-such-output guard, the unchanged-profile skip \
             (withdrawing nothing: the installed profile stands) and six \
             refusal shapes before the tag reads: open, stat, \
             non-regular, oversized, read error, and grew-past-the-cap"
        );
        assert_eq!(
            before_reads.matches("clear_stored(self);").count(),
            6,
            "every refusal before the tag reads must withdraw the stored \
             calibration, or a deleted profile keeps its ramp"
        );
        assert_eq!(
            before_reads
                .matches("self.apply_effective_gamma(&output);")
                .count(),
            6,
            "every refusal must reprogram the ramp that remains, or the \
             withdrawn calibration stays in the CRTC until the next change"
        );
    }

    /// A loaded calibration ramp that cannot be programmed — an output with
    /// no CRTC gamma, nested or virtual — must be said out loud where it
    /// failed to land, not only counted as loaded. `apply_effective_gamma`
    /// already warns when it has a ramp and no CRTC to wear it on; the
    /// store site additionally checks the result and warns with the entry
    /// count, so "N entries from <path>" never reads as applied when it
    /// was not. Pinned on the source, comments stripped.
    #[test]
    fn an_unprogrammable_calibration_is_logged_as_such() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn load_output_icc(")
            .expect("load_output_icc in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = strip_line_comments(&rest[..end]);

        let store = body
            .find("self.gamma_vcgt.insert(name.to_owned(), ramp.clone());")
            .expect("the vcgt store in load_output_icc");
        let gate = body
            .find("if !self.cm_enabled")
            .expect("the colour-pipeline gate in load_output_icc");
        let between = &body[store..gate];
        assert!(
            between.contains("if !self.apply_effective_gamma(&output)"),
            "storing a ramp must check that it was programmed, and say so \
             when this output cannot take it"
        );
        assert!(
            between.contains("could not be programmed on this output"),
            "an unprogrammable calibration must be logged as unprogrammable, \
             with its origin"
        );

        // And the no-CRTC-gamma arm of `apply_effective_gamma` itself warns
        // when a ramp is loaded: that is what a nested compositor's log
        // shows instead of a silent nothing.
        let apply_start = source
            .find("pub fn apply_effective_gamma(")
            .expect("apply_effective_gamma in outputs.rs");
        let apply_body = strip_line_comments(block_at(source, apply_start));
        assert!(
            apply_body.contains("gamma_vcgt.contains_key(&name)"),
            "the no-gamma arm must know a ramp is loaded before it can warn"
        );
        assert!(
            apply_body.contains("no CRTC"),
            "the no-gamma arm must warn that nothing could be programmed"
        );
    }

    #[test]
    fn disabling_an_output_repairs_topology_without_tearing_down_client_controls() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub(crate) fn set_output_enabled(")
            .expect("set_output_enabled in outputs.rs");
        let body = strip_line_comments(block_at(source, start));
        assert!(
            body.contains("self.promote_mirrors_and_repair_active("),
            "set_output_enabled must promote mirrors and move active_output off a disabled head"
        );
        assert!(
            body.contains("drop_pending_screenshots_for("),
            "set_output_enabled must answer portal screenshots waiting on the \
             disabled head now, not on the next housekeeping tick"
        );
        assert!(
            !body.contains("output_removed"),
            "disabling an output must not run unplug cleanup (output_removed)"
        );
        assert!(
            !body.contains("output_gone"),
            "disabling an output must not tear down output-power or gamma client controls"
        );
        assert!(
            !body.contains("self.output_vrr.remove("),
            "disabling an output must keep the head's VRR policy: it is the same \
             panel when the output is turned back on, unlike an unplug"
        );
    }

    /// How the live state reaches `validate_output_configuration`: every output
    /// the compositor knows, whether it is on, whether it is a mirror sink, and
    /// where the layout has it.
    ///
    /// The rule itself — bounds, mirror sourcing, the last-on guard — is a pure
    /// function and is tested directly in `output_management.rs`. What cannot be
    /// built in a unit test is a `ViewportState` (it needs a display, a seat and
    /// a renderer), so the reading of it into those facts is pinned on the
    /// source: a head that is switched off has to be visible to the rule (a
    /// configuration names it to turn it back on), and a mirror sink is lit
    /// without owning a rectangle, so `enabled` and `mirrored` are both read.
    #[test]
    fn apply_output_configuration_asks_the_rule_about_the_physical_heads() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn apply_output_configuration(")
            .expect("apply_output_configuration in outputs.rs");
        let body = strip_line_comments(block_at(source, start));
        assert!(
            body.contains(".physical_outputs()"),
            "the rule has to see heads that are switched off as well: a \
             configuration names them to turn them back on"
        );
        assert!(
            body.contains("self.output_is_enabled(&output)"),
            "a screen counts as on only while its output says it is enabled"
        );
        assert!(
            body.contains("self.output_mirrors.contains_key(&output.name())"),
            "a mirror sink is lit without owning a rectangle, so the rule needs \
             both facts"
        );
        assert!(
            body.contains("validate_output_configuration("),
            "the rule is the pure function, not a second copy of it inline"
        );
        assert!(
            !body.contains("layout_rect_ok("),
            "bound checks belong to validate_output_configuration, where a test \
             can drive them"
        );
    }

    /// A head that is switched off has to be advertised as one, over every
    /// backend and not only the DRM one.
    ///
    /// `wlr-randr` and kanshi learn the layout from these heads: an output
    /// that vanishes from the list while its `wl_output` global survives
    /// cannot be turned back on from the protocol, because the client has
    /// nothing left to name. `heads()` used to read the switched-off set from
    /// `udev.surfaces()`, which the headless backend does not have, so a
    /// disabled virtual output was finished to every client while still
    /// existing. Nothing in a unit test can build a `ViewportState` (it needs
    /// a display, a seat and a renderer), so — as the other guards in this
    /// module do — the wiring is pinned on the source.
    #[test]
    fn a_disabled_head_is_advertised_by_every_backend_not_only_udev() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source.find("pub fn heads(").expect("heads in outputs.rs");
        let body = strip_line_comments(block_at(source, start));

        assert!(
            body.contains("for output in self.physical_outputs()"),
            "the disabled-head pass has to walk the outputs that exist, not one backend's surfaces"
        );
        assert!(
            !body.contains("udev"),
            "a udev-only disabled-head pass finishes a disabled virtual output to \
             wlr-randr and kanshi: the head disappears while its wl_output global stays"
        );
        // The predicate that decides "off" is the one the enabled pass already
        // uses, so the two halves of the list cannot disagree about an output
        // — enabled in neither pass is an output nobody is told about.
        assert!(
            body.contains("if self.output_is_enabled(&output)"),
            "the disabled pass must ask `output_is_enabled`, the same predicate the \
             enabled pass filters on"
        );
        assert!(
            body.contains("self.output_mirrors.contains_key(&output.name())"),
            "a mirror sink is not a head of its own: it is deliberately unmapped and \
             must not be advertised as a switched-off one"
        );
        assert!(
            body.contains("enabled: false"),
            "the head pushed for a switched-off output must say it is off"
        );
    }

    /// The head list is only as complete as the enumeration behind it.
    ///
    /// `physical_outputs()` is what `heads()` walks, and it used to return
    /// after the first backend it recognised: on a DRM session every virtual
    /// output was missing from the enumeration, and a switched-off one — which
    /// is only reachable from `headless.outputs`, being unmapped from the
    /// space — went with them.
    #[test]
    fn every_backend_contributes_its_heads() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn physical_outputs(")
            .expect("physical_outputs in outputs.rs");
        let body = strip_line_comments(block_at(source, start));

        assert!(
            body.contains("udev.surfaces()"),
            "a DRM session's heads come from the udev surfaces"
        );
        assert!(
            body.contains("headless.outputs.values()"),
            "a virtual output is a head too, and beside real monitors it is only \
             in headless.outputs"
        );
        assert!(
            !body.contains("return"),
            "returning after one backend drops the other's heads; the enumeration \
             is the union"
        );
    }

    /// The desk is one buffer, not one per monitor: the shell paints the whole
    /// layout into a single dmabuf, so what has to fit a frame is the *span*
    /// of the rectangles. Every coordinate and every rectangle is already
    /// bounded on its own, which is exactly why a second monitor at x=20000
    /// passed: the desk is then 21920 pixels wide — past `MAX_MODE_DIM`, past
    /// the largest texture a GPU will take — while each coordinate sits well
    /// inside `MAX_LAYOUT_COORD`. A dry run is the protocol's own question
    /// ("would this apply?"), so it must not answer `succeeded` to a desk no
    /// allocation can satisfy.
    #[test]
    fn a_layout_spanning_more_than_a_frame_is_refused() {
        use crate::handlers::test_client::Harness;
        use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
        use smithay::utils::Transform;

        let mut h = Harness::new("layout-extent");
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        let second = Output::new(
            "UNIT-2".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Viewport".to_owned(),
                model: "Unit".to_owned(),
                serial_number: String::new(),
            },
        );
        second.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((20_000, 0).into()),
        );
        second.set_preferred(mode);
        h.state.map_output_at(&second, (20_000, 0));

        // A change list that leaves the layout as it stands is exactly what
        // the pre-fix validation waved through; it only looked at each
        // rectangle against the coordinate bound.
        assert!(
            !h.state.apply_output_configuration(&[], true),
            "a 21920-pixel-wide layout (UNIT-1 at 0, UNIT-2 at 20000) was accepted, \
             but no GPU can allocate the shell's buffer for it"
        );

        // Side by side the same two screens are an ordinary desk.
        h.state.map_output_at(&second, (1920, 0));
        assert!(
            h.state.apply_output_configuration(&[], true),
            "a 3840x1080 desk is not a layout worth refusing"
        );
    }

    /// The guard at the top of `update_output_vrr` reads a hit in
    /// `output_vrr_wanted` as "this request is already in force", so recording
    /// a *refused* request there ended the conversation: `use_vrr` never ran,
    /// the display was left doing whatever it was doing, and nothing asked
    /// again — one unsupported or transient refusal pinned adaptive sync for
    /// the rest of the session. Only the acceptance may be recorded; the
    /// refusal is remembered on the surface for the log alone. A real DRM rig
    /// cannot be built in a unit test, so — as the guards above do — this
    /// pins the two arms in the source they are written in, with comments
    /// stripped so prose quoting either line cannot satisfy it.
    #[test]
    fn a_refused_vrr_request_is_asked_again_instead_of_recorded() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn update_output_vrr(")
            .expect("update_output_vrr in outputs.rs");
        let body = strip_line_comments(block_at(source, start));

        let accepted = block_at(
            &body,
            body.find("Ok(()) =>")
                .expect("the Ok arm of update_output_vrr"),
        );
        assert!(
            accepted.contains("self.output_vrr_wanted.insert("),
            "an accepted request is what the guard compares against, so it has to be recorded"
        );
        assert!(
            accepted.contains("surface.vrr_refused = None;"),
            "a request that got through has to clear the refusal it was logged under, or a \
             later refusal of the same value goes unreported"
        );
        assert!(
            accepted.contains("surface.vrr_retry_at = None;"),
            "a request that got through has to clear the backoff, or the next refusal \
             would be skipped until a clock nobody set has run out"
        );

        let refused = block_at(
            &body,
            body.find("Err(e) =>")
                .expect("the Err arm of update_output_vrr"),
        );
        assert!(
            !refused.contains("self.output_vrr_wanted.insert("),
            "a refused VRR request must not be recorded as the applied one: the guard at the \
             top of update_output_vrr would read it as already in force and suppress every \
             later attempt, for the rest of the session"
        );
        assert!(
            refused.contains("surface.vrr_refused = Some(wanted)"),
            "the refusal still has to be remembered on the surface, so retrying it every frame \
             does not write a log line every frame"
        );
        assert!(
            refused.contains("surface.vrr_retry_at ="),
            "a refused request has to stamp the backoff: without it a panel that cannot do \
             VRR is asked every frame for the rest of the session"
        );
        assert!(
            refused.contains("VRR_REFUSAL_BACKOFF"),
            "the backoff is the shared constant, so the refusal does not carry a second \
             private clock"
        );
        assert!(
            refused.contains("tracing::debug!"),
            "the surface cannot do this is worth a line in the log, once"
        );
    }

    /// A refused `use_vrr` used to be retried on the very next frame, and
    /// `update_output_vrr` runs once per output per frame — so a panel that
    /// cannot do VRR paid a failed DRM call at refresh rate for the whole
    /// session. The refusal now stamps a backoff clock on the surface and
    /// the frame path skips the call until it passes; the refusal is still
    /// not recorded as applied (see the test above), it is just asked on a
    /// clock instead of every frame. A DRM rig cannot be built here, so
    /// this pins the skip guard and the clock-clear beside every
    /// `output_vrr_wanted` removal in the source.
    #[test]
    fn a_refused_vrr_request_backs_off_until_the_state_it_was_measured_under_changes() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let body = strip_line_comments(source);

        assert!(
            body.contains("surface.vrr_retry_at")
                && body.contains(".is_some_and(|at| at > std::time::Instant::now())"),
            "the frame path has to skip a refusal that is still backing off, or the \
             failed DRM call is paid every frame"
        );

        // Every place that drops the applied-request record for a head is a
        // change to the state its refusal was measured under — a modeset,
        // an enable toggle, a new VRR policy, an unplug — and each has to
        // clear the backoff beside it, or a refusal measured under the old
        // state would outlive it for up to the backoff.
        let clears = body.matches("surface.vrr_retry_at = None;").count();
        assert!(
            clears >= 4,
            "every output_vrr_wanted removal for a head must clear its backoff too: \
             found {clears} clears, want at least the acceptance, the mode, the \
             enable and the policy paths"
        );
    }

    /// `desired_vrr` is asked once per output per frame. The content type it
    /// answers with is worked out by the commit (`notify_content_change`), so
    /// the frame path must read the cached value instead of locking every node
    /// of every window's surface tree again for an answer that only a commit
    /// can move. And the fullscreen half must read the *acknowledged* state
    /// (`is_fullscreen`), not the pending request (`wants_fullscreen`): VRR
    /// follows what is drawn, and the pending bit is set from the moment a
    /// client asks — while the window is still the size it was, on the output
    /// it was on — which is the same split auto-HDR was fixed to read.
    #[test]
    fn the_per_frame_vrr_answer_reads_the_cached_content_type() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn desired_vrr(")
            .expect("desired_vrr in outputs.rs");
        let body = strip_line_comments(block_at(source, start));
        assert!(
            body.contains("view.content.as_str()"),
            "desired_vrr must read the content type the commit cached on the view"
        );
        assert!(
            !body.contains("with_surface_tree_downward"),
            "desired_vrr must not walk a surface tree once per output per frame"
        );
        assert!(
            body.contains("view.is_fullscreen()"),
            "desired_vrr must read the acknowledged fullscreen state, the state \
             being drawn — not the pending request"
        );
        assert!(
            !body.contains("view.wants_fullscreen()"),
            "desired_vrr must not follow the pending fullscreen request: the bit \
             is set while the window is still drawn at its old size on its old \
             output, and stays set until an un-fullscreen configure is acked"
        );
        let empty_at = body
            .find("if self.output_vrr.is_empty()")
            .expect("desired_vrr fast-paths empty output_vrr");
        let name_at = body
            .find("target.name()")
            .expect("desired_vrr looks up target.name() when overrides exist");
        assert!(
            empty_at < name_at,
            "desired_vrr must fast-path empty output_vrr before allocating target.name()"
        );
    }

    #[test]
    fn desired_vrr_fast_path_respects_adaptive_sync_and_overrides() {
        use crate::ViewportState;
        use viewport_ipc::event::VrrMode;

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("an output");
        let output = state.any_output_by_name(&name).expect("output handle");

        assert!(state.output_vrr.is_empty());
        state.adaptive_sync = false;
        assert!(!state.desired_vrr(&output));
        state.adaptive_sync = true;
        assert!(state.desired_vrr(&output));

        // Explicit per-output override still wins over adaptive_sync.
        state.output_vrr.insert(name, VrrMode::Off);
        assert!(!state.desired_vrr(&output));
    }

    /// A profile whose bytes did not change is not re-applied: no re-parse,
    /// no re-bake, no cube re-upload. The record that decides it is written
    /// only once a load is fully applied, so a profile read while its bake
    /// is still in flight is not mistaken for the installed one — and the
    /// comparison is on the bytes, where a changed file behind a kept path
    /// (or kept timestamp) still counts as changed.
    ///
    /// The helpers above build the state the way the mirror test does; the
    /// profile is a matrix-and-curve one the inline fallback (no channel
    /// attached) bakes synchronously, so `icc_loaded` is written by the time
    /// the first load returns.
    #[test]
    fn an_unchanged_profile_is_not_reloaded_or_rebaked() {
        use crate::ViewportState;

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        // Colour management on: with it off the cube half is skipped by
        // design and there is nothing to rebake. (The constructor's flag
        // decides only whether the CM global is advertised; the load path
        // reads the field.)
        state.cm_enabled = true;
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("an output");

        // A temp profile file: a matrix-and-curve profile (identity
        // transform) with a full-scale vcgt table, written from the icc
        // test helpers' shapes.
        let dir = std::env::temp_dir().join(format!("viewport-icc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("monitor.icc");
        let path_str = path.to_str().expect("utf8 path");
        write_test_profile(&path, false);

        state.load_output_icc(&name, path_str);
        let installed = state
            .icc_loaded
            .get(&name)
            .expect("the first load records what it applied")
            .clone();
        let token = state
            .icc_cubes
            .get(&name)
            .expect("the first load installs a cube")
            .token;
        assert!(state.gamma_vcgt.contains_key(&name));

        // Same file, same bytes: the record stands, the cube is the same
        // cube (same token — the renderer will not re-upload), and the
        // calibration is still there.
        state.load_output_icc(&name, path_str);
        assert_eq!(state.icc_loaded.get(&name), Some(&installed));
        assert_eq!(state.icc_cubes.get(&name).map(|c| c.token), Some(token));
        assert!(state.gamma_vcgt.contains_key(&name));

        // A changed file behind the same path is a new profile: reloaded,
        // re-baked (a fresh token), and re-recorded.
        write_test_profile(&path, true);
        state.load_output_icc(&name, path_str);
        assert_ne!(state.icc_loaded.get(&name), Some(&installed));
        assert_ne!(state.icc_cubes.get(&name).map(|c| c.token), Some(token));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Removing the `icc` key unloads the profile: ramp, cube and record
    /// all go, so nothing of it survives to be re-applied on a VT restore —
    /// and a bake still in flight is superseded, its result dropped on
    /// arrival instead of installing a cube for a profile that is gone.
    #[test]
    fn unloading_a_profile_takes_ramp_cube_and_record_with_it() {
        use crate::state::{IccBakeResult, IccLoaded};
        use crate::ViewportState;

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        state.cm_enabled = true;
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("an output");

        let dir = std::env::temp_dir().join(format!("viewport-icc-unload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("monitor.icc");
        let path_str = path.to_str().expect("utf8 path");
        write_test_profile(&path, false);
        state.load_output_icc(&name, path_str);
        assert!(state.gamma_vcgt.contains_key(&name));
        assert!(state.icc_cubes.contains_key(&name));
        assert!(state.icc_loaded.contains_key(&name));

        // A bake still in flight when the key goes away: generation 7 is
        // expected, the unload drops it, and the late result is dropped.
        state.icc_bakes.insert(name.clone(), 7);
        state.unload_output_icc(&name);
        assert!(
            !state.gamma_vcgt.contains_key(&name),
            "the ramp goes with the key"
        );
        assert!(
            !state.icc_cubes.contains_key(&name),
            "the cube goes with the key"
        );
        assert!(
            !state.icc_loaded.contains_key(&name),
            "the record goes with the key"
        );
        assert!(
            !state.icc_bakes.contains_key(&name),
            "the in-flight bake is superseded"
        );

        state.install_icc_cube(IccBakeResult {
            name: name.clone(),
            generation: 7,
            cube: crate::icc::Cube {
                token: 0,
                samples: std::sync::Arc::new(vec![[0.0, 0.0, 0.0, 1.0]]),
            },
            loaded: IccLoaded {
                path: path_str.to_owned(),
                bytes: Vec::new(),
            },
        });
        assert!(
            !state.icc_cubes.contains_key(&name),
            "a bake that lands after the unload must not resurrect the cube"
        );
        assert!(
            !state.icc_loaded.contains_key(&name),
            "nor the record that would skip its next load"
        );

        // And a head that never had a profile unloads as a no-op.
        state.unload_output_icc(&name);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bake result that lands after its profile was removed is dropped — and
    /// stays dropped when another profile has taken its place.
    ///
    /// The generation is what decides it, so removing the entry is only a
    /// tombstone while no later bake can mint the number a stale result still
    /// carries. `icc_bakes.get(name) + 1` broke that: load A (1), unload, load
    /// B (1) gave B's bake the number A's was started under, and A's result —
    /// a cube baked from the profile that had been removed — installed under
    /// B's name. The counter never repeats, so the ABA cannot happen; this
    /// test walks both halves: the result after a removal with nothing to
    /// replace the profile, and the result after a removal followed by a new
    /// load.
    #[test]
    fn a_bake_that_lands_after_its_profile_was_removed_is_dropped() {
        use crate::state::{IccBakeResult, IccLoaded};
        use crate::ViewportState;

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        state.cm_enabled = true;
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("an output");

        let result = |generation: u64, grey: f32| IccBakeResult {
            name: name.clone(),
            generation,
            cube: crate::icc::Cube {
                token: 0,
                samples: std::sync::Arc::new(vec![[grey, grey, grey, 1.0]]),
            },
            loaded: IccLoaded {
                path: "/profiles/first.icc".to_owned(),
                bytes: vec![1],
            },
        };

        // A bake in flight, and the profile goes away with nothing replacing
        // it: the entry is gone, so there is nothing for the result to match.
        let first = state.begin_icc_bake(&name);
        state.unload_output_icc(&name);
        assert!(
            !state.icc_bakes.contains_key(&name),
            "the unload has to drop the in-flight expectation"
        );
        state.install_icc_cube(result(first, 0.25));
        assert!(
            !state.icc_cubes.contains_key(&name),
            "a bake that lands after the removal must not install a cube"
        );
        assert!(
            !state.icc_loaded.contains_key(&name),
            "nor the record that would skip the next load"
        );

        // A different profile arrives, so a second bake is started. It must not
        // be handed the first one's generation: the first result is still out
        // there, and a reused number would let it install under this profile.
        let second = state.begin_icc_bake(&name);
        assert_ne!(
            first, second,
            "a bake generation must never be reused, or a late result from the \
             removed profile matches the new one's expectation"
        );
        state.install_icc_cube(result(first, 0.25));
        assert!(
            !state.icc_cubes.contains_key(&name),
            "the first profile's cube must not install under the second"
        );
        assert_eq!(
            state.icc_bakes.get(&name).copied(),
            Some(second),
            "the newer bake is still the one this output is waiting for"
        );

        // And the bake that is actually expected installs, token minted on
        // this thread, with its own record.
        state.install_icc_cube(result(second, 0.75));
        let cube = state
            .icc_cubes
            .get(&name)
            .expect("the second bake installs");
        assert_eq!(cube.samples[0][0], 0.75);
        assert_eq!(
            state
                .icc_loaded
                .get(&name)
                .map(|loaded| loaded.path.as_str()),
            Some("/profiles/first.icc"),
            "the record belongs to the bake that landed"
        );
        assert!(
            !state.icc_bakes.contains_key(&name),
            "an installed bake is no longer in flight"
        );
    }

    /// Re-enabling a head leaves exactly one `wl_output` global advertised for
    /// it — one registry, and a replace that withdraws before it creates.
    ///
    /// `needs_global` used to be a disjunction over two backends' maps: the
    /// udev surface's `global` field and the headless `globals` map. The second
    /// arm — "the headless map does not know this name" — is true for every DRM
    /// head as soon as any virtual output exists, so re-enabling a monitor that
    /// still held its global created a second one and overwrote the only
    /// reference to the first. Reading either map back cannot see that: the map
    /// holds the newest id and says nothing about the older global still being
    /// advertised. So this asks a real client what the server puts in its
    /// registry — a leaked global is in that list even though nothing records it
    /// any more.
    #[test]
    fn re_enabling_a_head_advertises_one_wl_output_global() {
        use std::os::unix::net::UnixStream;
        use wayland_client::globals::{registry_queue_init, GlobalListContents};
        use wayland_client::protocol::wl_registry;
        use wayland_client::{Connection, Dispatch, QueueHandle};

        struct RegistryCounter;
        impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for RegistryCounter {
            fn event(
                _: &mut Self,
                _: &wl_registry::WlRegistry,
                _: wl_registry::Event,
                _: &GlobalListContents,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("a virtual head");
        let output = state.any_output_by_name(&name).expect("the head");
        let first_global = state
            .output_globals
            .get(&name)
            .cloned()
            .expect("a head is advertised when it appears");

        // Off and on again: the path that used to ask both backends and answer
        // "no global" for a head that had one. The global it had is still
        // there, and still the same one — a re-enable that recreated it would
        // send every client a removal and a new advertisement for a head that
        // never went away.
        state.set_output_enabled(&output, false);
        state.set_output_enabled(&output, true);
        assert_eq!(
            state.output_globals.get(&name),
            Some(&first_global),
            "the head kept its global through the power cycle"
        );

        // And the create path itself replaces rather than adds: this is what a
        // re-enable used to reach, and a second global for one name must not
        // survive it.
        crate::state::install_output_global(
            &state.display_handle,
            &mut state.output_globals,
            &output,
        );
        assert!(
            state.output_globals.contains_key(&name),
            "the replacement is recorded"
        );

        // What a client sees. The client blocks in its own roundtrip, so the
        // server has to be driven from here until it has answered.
        let socket = std::path::PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR is set for a session"),
        )
        .join(&state.socket_name);
        let stream = UnixStream::connect(&socket).expect("connect to the compositor's socket");
        let client = std::thread::spawn(move || {
            let connection = Connection::from_socket(stream).expect("client connection");
            let (globals, _queue) =
                registry_queue_init::<RegistryCounter>(&connection).expect("the registry");
            globals
                .contents()
                .clone_list()
                .into_iter()
                .filter(|global| global.interface == "wl_output")
                .count()
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !client.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "the compositor never answered the test client"
            );
            let _ = event_loop.dispatch(std::time::Duration::from_millis(5), &mut state);
            let _ = state.display_handle.flush_clients();
        }
        let advertised = client.join().expect("the client thread");

        assert_eq!(
            advertised, 1,
            "one head must be advertised as one wl_output: a second global for \
             the same screen is still bound by clients and nothing holds its id \
             to withdraw it"
        );
    }

    /// The two reload shapes that unload, pinned on their sources (a reload
    /// needs a live config file and outputs, neither of which a unit test
    /// builds): `apply_output_config` unloads a head whose entry stopped
    /// naming `icc`, and `apply_config` unloads a head the new block stopped
    /// naming at all. Both halves have to be there — each is a way the key's
    /// removal reaches the screen, and missing either leaves a calibration
    /// installed with nothing in the file left to say why.
    #[test]
    fn a_reload_that_removes_the_icc_key_unloads_the_profile() {
        // `apply_output_config` lives in state.rs, not here.
        let state = include_str!("../state.rs");
        let state = state.split("#[cfg(test)]").next().unwrap_or(state);
        assert!(
            state.contains("None => self.unload_output_icc(name)"),
            "apply_output_config must unload a head whose entry stopped naming icc"
        );

        let config = include_str!("config_apply.rs");
        let config = config.split("#[cfg(test)]").next().unwrap_or(config);
        assert!(
            config.contains("self.unload_output_icc(&name)"),
            "apply_config must unload a head the new outputs block stopped naming"
        );
        assert!(
            config.contains("!file.outputs.contains_key(*name)"),
            "only a head named before and dropped now is unloaded; a head \
             never in the block never had a profile to take off"
        );
    }

    /// Write a matrix-and-curve ICC profile (sRGB primaries, gamma-2.2
    /// curves) with a full-scale vcgt table — optionally with the table's
    /// values shifted, so two writes differ in bytes. The shapes mirror
    /// `icc::transform_tests`' fixtures, inlined here because those helpers
    /// are `pub(in crate::icc)`.
    fn write_test_profile(path: &std::path::Path, shifted: bool) {
        const SRGB_D50: [[f64; 3]; 3] = [
            [0.436_074_7, 0.385_064_9, 0.143_080_4],
            [0.222_504_5, 0.716_878_6, 0.060_616_9],
            [0.013_932_2, 0.097_104_5, 0.714_173_3],
        ];
        let fixed = |value: f64| ((value * 65536.0).round() as i32).to_be_bytes();
        let fixed_bytes = |value: f64| fixed(value);
        let xyz_tag = |value: [f64; 3]| -> Vec<u8> {
            let mut data = b"XYZ \0\0\0\0".to_vec();
            for component in value {
                data.extend_from_slice(&fixed_bytes(component));
            }
            data
        };
        let curv_gamma = |gamma: f64| -> Vec<u8> {
            let mut data = b"curv\0\0\0\0".to_vec();
            data.extend_from_slice(&1u32.to_be_bytes());
            data.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
            data
        };
        let column = |index: usize| [SRGB_D50[0][index], SRGB_D50[1][index], SRGB_D50[2][index]];
        let mut vcgt = Vec::new();
        vcgt.extend_from_slice(b"vcgt");
        vcgt.extend_from_slice(&0u32.to_be_bytes());
        vcgt.extend_from_slice(&0u32.to_be_bytes());
        vcgt.extend_from_slice(&3u16.to_be_bytes());
        vcgt.extend_from_slice(&4u16.to_be_bytes());
        vcgt.extend_from_slice(&2u16.to_be_bytes());
        vcgt.extend_from_slice(&0u16.to_be_bytes());
        // Three identical channels (`i / 3` of full scale in each): the
        // loop variable itself is unused, which is the shape of the table.
        for _channel in 0..3u16 {
            for i in 0..4u16 {
                // Every channel ends at full scale and moves, at either
                // offset's read: entry `i` of channel `c` is `i / 3` of full
                // scale. The shifted variant is the same table with every
                // entry nudged, so the two writes differ in bytes (the only
                // way the reload tests tell them apart) while both still
                // read as calibrations.
                let base = (u32::from(i) * 65535 / 3) as u16;
                let value = if shifted {
                    base.saturating_add(1)
                } else {
                    base
                };
                vcgt.extend_from_slice(&value.to_be_bytes());
            }
        }
        let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"wtpt", xyz_tag([0.9642, 1.0, 0.8249])),
            (b"rXYZ", xyz_tag(column(0))),
            (b"gXYZ", xyz_tag(column(1))),
            (b"bXYZ", xyz_tag(column(2))),
            (b"rTRC", curv_gamma(2.2).to_vec()),
            (b"gTRC", curv_gamma(2.2).to_vec()),
            (b"bTRC", curv_gamma(2.2).to_vec()),
            (b"vcgt", vcgt),
        ];
        tags.sort_by(|a, b| a.0.cmp(b.0));
        let mut header = vec![0u8; 128];
        header[8..12].copy_from_slice(&0x0430_0000u32.to_be_bytes());
        header[12..16].copy_from_slice(b"mntr");
        header[16..20].copy_from_slice(b"RGB ");
        header[20..24].copy_from_slice(b"XYZ ");
        header[36..40].copy_from_slice(b"acsp");
        header[68..72].copy_from_slice(&fixed(0.9642));
        header[72..76].copy_from_slice(&fixed(1.0));
        header[76..80].copy_from_slice(&fixed(0.8249));
        let mut body = Vec::new();
        let mut table = Vec::new();
        let mut offset = 132 + 12 * tags.len();
        for (signature, data) in &tags {
            while !offset.is_multiple_of(4) {
                body.push(0);
                offset += 1;
            }
            table.extend_from_slice(*signature);
            table.extend_from_slice(&(offset as u32).to_be_bytes());
            table.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
            offset += data.len();
        }
        let total = (128 + 4 + table.len() + body.len()) as u32;
        header[0..4].copy_from_slice(&total.to_be_bytes());
        let mut out = header;
        out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        out.extend_from_slice(&table);
        out.extend_from_slice(&body);
        std::fs::write(path, out).expect("write the test profile");
    }

    /// A refused client ramp is not kept as the output's ramp: the stored
    /// copy exists for VT restore and GPU recovery, and a curve the CRTC
    /// already turned down resurrecting days later — after its control was
    /// failed and forgotten — is a colour shift nobody asked for. Pinned on
    /// the source, because programming a ramp needs a DRM rig.
    #[test]
    fn a_refused_client_ramp_is_not_stored_for_restore() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn set_output_gamma(")
            .expect("set_output_gamma in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = strip_line_comments(&rest[..end]);
        let programmed = body
            .find("let programmed = self.apply_effective_gamma(output);")
            .expect("set_output_gamma programmes through apply_effective_gamma");
        let cleared = body[programmed..]
            .find("self.gamma_ramps.remove(&name);")
            .expect("a refused ramp is cleared from the stored map");
        assert!(
            body[programmed..programmed + cleared].contains("if !programmed"),
            "the clear has to be the refusal branch: a successful ramp is \
             kept for restore, a refused one is not"
        );
    }

    /// The CRTC's gamma size is bounded where it is read, so no caller
    /// multiplies an unbounded number into an allocation or a length check.
    /// Pinned on the source, because reading it needs a DRM rig.
    #[test]
    fn the_crtc_gamma_size_is_bounded_where_it_is_read() {
        let source = include_str!("outputs.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn output_gamma_size(")
            .expect("output_gamma_size in outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        let body = strip_line_comments(&rest[..end]);
        assert!(
            body.contains("length <= MAX_GAMMA_ENTRIES"),
            "a size past the cap must read as no gamma at all, not as a \
             number callers multiply unchecked"
        );
    }

    /// A copy of `source` without whole-line comments, so an invariant about
    /// code cannot be satisfied by prose that quotes the code.
    fn strip_line_comments(source: &str) -> String {
        source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The braced block that starts at the first `{` at or after `at`.
    fn block_at(source: &str, at: usize) -> &str {
        let open = at + source[at..].find('{').expect("an opening brace");
        let mut depth = 0usize;
        for (offset, ch) in source[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &source[open..=open + offset];
                    }
                }
                _ => {}
            }
        }
        panic!("unbalanced braces at byte {at}");
    }
}
