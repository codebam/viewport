// SPDX-License-Identifier: GPL-3.0-or-later
//
// Output configuration (`output.configure`) and Smithay/IPC transform mapping.

use smithay::output::{Mode as OutputMode, Output, Scale};
use smithay::utils::Transform as SmithayTransform;

use viewport_ipc::request::{ModeRequest, OutputConfigure};
use viewport_ipc::Transform;

use crate::state::ViewportState;

use super::reject;

/// The modeline a `mode` request resolves to, if it names one.
///
/// An exact modeline the display advertised wins; a custom one is the fallback
/// for unusual panels. A request with no refresh (`0`) takes the first
/// advertised mode at that size, which is not necessarily the one being driven
/// now — so this is also what tells "any rate at this size" from "already
/// there" for the no-op checks below.
fn resolve_output_mode(output: &Output, requested: ModeRequest) -> Option<OutputMode> {
    let exact = output.modes().into_iter().find(|m| {
        m.size.w == requested.width
            && m.size.h == requested.height
            && (requested.refresh == 0 || m.refresh == requested.refresh)
    });
    exact.or_else(|| {
        (requested.width > 0 && requested.height > 0 && requested.refresh > 0).then(|| OutputMode {
            size: (requested.width, requested.height).into(),
            refresh: requested.refresh,
        })
    })
}

/// Whether `config` would leave `output` exactly as it already is.
///
/// Only the fields the request names are compared: an absent field is an
/// instruction to leave that one alone, not a request to reset it. A request
/// to switch off a screen that is already off is the whole request, because
/// `output_configure` returns from its disabled branch before reading any other
/// field — that first branch still owes the layout tell, which is why the
/// caller asks about the first application separately.
pub(crate) fn output_configure_matches_live(
    state: &ViewportState,
    output: &Output,
    config: &OutputConfigure,
) -> bool {
    // Resolve the named mode first: an unresolvable mode matches nothing,
    // even beside a power request that would otherwise be treated as a no-op
    // on a head that is already off. Returning false hands it to
    // `output_configure`, which refuses the whole message.
    let resolved_mode = match config.mode {
        Some(requested) => match resolve_output_mode(output, requested) {
            Some(mode) => Some(mode),
            None => return false,
        },
        None => None,
    };
    if config.enabled == Some(false) {
        return !state.output_is_enabled(output);
    }

    if let Some(mode) = resolved_mode {
        // Preferred as well as current: naming a mode also makes it the
        // advertised preferred one, so a head whose current mode matches but
        // whose preferred mode does not still has that repair coming.
        if output.current_mode() != Some(mode) || output.preferred_mode() != Some(mode) {
            return false;
        }
    }
    if let Some(scale) = config.scale {
        if output.current_scale().fractional_scale() != scale {
            return false;
        }
    }
    if let Some(transform) = config.transform {
        if output.current_transform() != to_smithay_transform(transform) {
            return false;
        }
    }
    // The map `output_configure` writes, not `configured_vrr`: a request that
    // pins the policy this head already has is a change even when the global
    // `adaptive_sync` default happens to give the same effective answer.
    let wanted_vrr = config.vrr.or(config.adaptive_sync.map(|enabled| {
        if enabled {
            viewport_ipc::event::VrrMode::Always
        } else {
            viewport_ipc::event::VrrMode::Off
        }
    }));
    if let Some(vrr) = wanted_vrr {
        if state.output_vrr.get(&output.name()) != Some(&vrr) {
            return false;
        }
    }
    if config.x.is_some() || config.y.is_some() {
        let Some(geometry) = state.space.output_geometry(output) else {
            // The path below maps the output at the requested position, so an
            // unmapped one is work even when the numbers agree with whatever
            // it carries while dark.
            return false;
        };
        if config.x.is_some_and(|x| x != geometry.loc.x)
            || config.y.is_some_and(|y| y != geometry.loc.y)
        {
            return false;
        }
    }

    // A mode, a scale, a rotation or a position maps an output that is
    // switched off back into the space as it applies, so one named for an
    // unmapped output is work even when its value matches what the output
    // carries while dark.
    let geometry_named = config.x.is_some()
        || config.y.is_some()
        || config.mode.is_some()
        || config.scale.is_some()
        || config.transform.is_some();
    if !state.output_is_enabled(output) && (geometry_named || config.enabled == Some(true)) {
        return false;
    }
    true
}

/// What a refused `output_configure` has to put back.
///
/// A mode request mutates the output's description, enables a dark head, arms
/// the twelve-second revert and records the head as touched before
/// `set_output_mode` is asked to program the CRTC, and `configure_mirror` can
/// reject a topology after the snapshot was taken. A refusal that returned
/// without undoing those left a head half-described, clients told a shape the
/// panel is not scanning, and a revert countdown for a change that never
/// landed. The prior values are captured once, before any of it.
struct OutputApplySnapshot {
    name: String,
    enabled: bool,
    transform: SmithayTransform,
    scale: Scale,
    vrr: Option<viewport_ipc::event::VrrMode>,
    vrr_wanted: Option<bool>,
    vrr_retry_at: Option<std::time::Instant>,
    touched_before: bool,
    revert_was_armed: bool,
}

impl OutputApplySnapshot {
    fn capture(state: &ViewportState, output: &Output) -> Self {
        let name = output.name();
        let vrr_retry_at = state.udev.as_ref().and_then(|udev| {
            udev.surfaces()
                .find(|surface| surface.output == *output)
                .and_then(|surface| surface.vrr_retry_at)
        });
        Self {
            vrr: state.output_vrr.get(&name).copied(),
            vrr_wanted: state.output_vrr_wanted.get(&name).copied(),
            touched_before: state.output_settings_touched.contains(&name),
            revert_was_armed: state.output_revert.is_some(),
            enabled: state.output_is_enabled(output),
            transform: output.current_transform(),
            scale: output.current_scale(),
            name,
            vrr_retry_at,
        }
    }
}

/// Undo the partial application a refused configure left behind.
fn rollback_output_configure(
    state: &mut ViewportState,
    output: &Output,
    snapshot: &OutputApplySnapshot,
    armed_revert_here: bool,
) {
    if state.output_is_enabled(output) != snapshot.enabled {
        state.set_output_enabled(output, snapshot.enabled);
        state.remap_placed_views();
    }
    output.change_current_state(None, Some(snapshot.transform), Some(snapshot.scale), None);
    match snapshot.vrr {
        Some(vrr) => {
            state.output_vrr.insert(snapshot.name.clone(), vrr);
        }
        None => {
            state.output_vrr.remove(&snapshot.name);
        }
    }
    match snapshot.vrr_wanted {
        Some(wanted) => {
            state
                .output_vrr_wanted
                .insert(snapshot.name.clone(), wanted);
        }
        None => {
            state.output_vrr_wanted.remove(&snapshot.name);
        }
    }
    if let Some(surface) = state
        .udev
        .as_mut()
        .and_then(|udev| udev.surfaces_mut().find(|s| s.output == *output))
    {
        surface.vrr_retry_at = snapshot.vrr_retry_at;
    }
    if !snapshot.touched_before {
        state.output_settings_touched.remove(&snapshot.name);
    }
    if armed_revert_here && !snapshot.revert_was_armed {
        state.output_revert = None;
        state.output_revert_prior_touched = None;
        state.output_revert_mirrors = None;
        state.output_revert_timer.cancel();
    }
    // The description and the layer map were moved for a shape the CRTC
    // refused; put the map and the layout clients see back in step with what
    // the panel is actually scanning.
    state.output_reshaped(output);
    state.notify_output_layout();
    state.advertise_outputs();
    state.needs_render = true;
}

pub(super) fn output_configure(state: &mut ViewportState, config: OutputConfigure) {
    // Including one that is already off, or it can never be turned back on:
    // a disabled output is unmapped from the space, and `output_by_name` only
    // sees what is mapped.
    let Some(output) = state.any_output_by_name(&config.name) else {
        reject(state, "output.configure", "no such output");
        return;
    };

    // A non-positive scale is refused outright, as `apply_output_configuration`
    // refuses it: a scale of zero or less is not a thing a monitor can have,
    // and it used to be dropped silently, which reported success for a change
    // that was never made. Before the enabled check below, so a message that
    // carries both is refused whole rather than half-applied — the same
    // validate-everything-first rule the management path runs.
    if let Some(scale) = config.scale {
        // `NaN <= 0.0` is false, so an infinite or NaN scale used to pass
        // this and reach the renderer. Every use of it assumes a real,
        // positive number. And a finite one is not enough on its own: `1e300`
        // collapses the geometry to a pixel and later overflows the cursor
        // load, so the same bounded predicate as the output-management path
        // is the one that decides.
        if !crate::output_management::output_scale_ok(scale) {
            reject(
                state,
                "output.configure",
                &format!("scale {scale} is outside the accepted range"),
            );
            return;
        }
    }
    // The same bounds the wlr-output-management path enforces. This request
    // comes from the shell or the CLI, so it is a trusted sender — but a page
    // mistake must not become a compositor abort, and an unbounded custom mode
    // here bypasses every check `apply_output_configuration` makes.
    if let Some(mode) = config.mode {
        use crate::output_management::custom_mode_size_ok;
        if !custom_mode_size_ok(mode.width, mode.height) {
            reject(
                state,
                "output.configure",
                "mode is larger than the compositor will carry",
            );
            return;
        }
        // `custom_mode_size_ok` bounds only the dimensions. A negative
        // refresh matches no advertised mode and fails the `refresh > 0`
        // custom fallback in `resolve_output_mode`, yet the request still
        // armed the 12 s revert and marked the head touched below — a
        // silent no-op reported as success. `i32::MAX` passed symmetrically
        // into a custom modeline with no ceiling. Refuse both here, whole
        // message, like the size check beside it. Zero is "any rate at this
        // size" and stays legal. The ceiling is `MAX_CUSTOM_REFRESH`, the
        // same one `set_custom_mode` enforces, so the two configuration
        // paths cannot disagree about what a head may carry.
        if mode.refresh < 0 || mode.refresh > crate::output_management::MAX_CUSTOM_REFRESH {
            reject(
                state,
                "output.configure",
                &format!("refresh {} is outside the accepted range", mode.refresh),
            );
            return;
        }
        // A size the output never advertised, with no rate to build a custom
        // modeline from, resolves to nothing: `resolve_output_mode` finds no
        // advertised mode and refuses the fallback. Every check above passed it
        // anyway, so the request armed the twelve-second revert, marked the head
        // touched and configured, and then applied no mode at all — `999x999@0`
        // reported success, changed nothing, and twelve seconds later the
        // countdown warned "no output.confirm within 12s" and put back a desktop
        // nothing had moved. Refused here, with the other per-field bounds and
        // before the change becomes provisional, so a position or scale beside
        // it is not applied either. Zero stays "any rate at this size" for the
        // sizes the connector does offer; a custom modeline needs the rate.
        if resolve_output_mode(&output, mode).is_none() {
            reject(
                state,
                "output.configure",
                &format!(
                    "mode {}x{}@{} is not one this output carries (a custom mode needs a refresh)",
                    mode.width, mode.height, mode.refresh
                ),
            );
            return;
        }
    }
    {
        use crate::output_management::layout_coord_ok;
        for coord in [config.x, config.y].into_iter().flatten() {
            if !layout_coord_ok(coord) {
                reject(
                    state,
                    "output.configure",
                    "position is outside the accepted layout",
                );
                return;
            }
        }
    }
    // What this request changes and where a returning head will be put.
    // Worked out before the geometry guard below: a bare enable and a mirror
    // detach both map a head back into the layout, and the rectangle they
    // will produce is one the guard has to validate with everything else.
    let previous_mirror = state.output_mirrors.get(&config.name).cloned();
    let wanted_mirror = config
        .mirror
        .as_deref()
        .filter(|source| !source.is_empty())
        .map(str::to_owned);
    let mirror_changed = config.mirror.is_some() && previous_mirror != wanted_mirror;
    let geometry_named = config.x.is_some()
        || config.y.is_some()
        || config.mode.is_some()
        || config.scale.is_some()
        || config.transform.is_some();
    let previously_enabled = state.output_is_enabled(&output);
    // A geometry request naming a switched-off head maps it back into the
    // space; it has to enable the head on the way, or the output sits dark in
    // `Space` and inflates the count the last-output guard below trusts.
    let auto_enable = config.enabled.is_none() && geometry_named && !previously_enabled;
    let enables_transition = !previously_enabled && (config.enabled == Some(true) || auto_enable);
    let mirror_detach = mirror_changed && wanted_mirror.is_none() && previous_mirror.is_some();
    let mirror_detach_maps = mirror_detach && previously_enabled;

    // A coordinate inside the bound is not a rectangle inside it: a monitor
    // at `MAX_LAYOUT_COORD` with any size puts its far edge past the bound
    // the pointer clamp later sums. `apply_output_configuration` refuses
    // that rectangle through `layout_rect_ok`; this path, which maps the
    // output itself, owes the same check against the projected logical
    // size — the mode, transform and scale named here where they are named,
    // the output's own where they are not.
    //
    // A geometry change that names no position is checked too, against the
    // position the output already has (or the one it will land at when
    // enabled, or the one it is remembered at): shrinking the scale,
    // rotating, or switching to a larger mode grows the rectangle in place,
    // and a far edge inside the bound at the old shape can be past it at the
    // new one. A bare enable is a geometry change too — `set_output_enabled`
    // maps the head again — and so is detaching a mirror sink, which
    // `configure_mirror` maps back beside its source. With no mode to project
    // — none named that resolves, and none current — there is no rectangle to
    // approve, so the request is refused rather than waved through: every
    // backend that registers an output gives it a mode, so this is the
    // fail-closed answer for one that has none.
    if geometry_named || enables_transition || mirror_detach_maps {
        use crate::output_management::{
            layout_extent, layout_extent_ok, logical_size, projected_rect_ok,
        };
        let current = output.current_mode();
        let mode_size = config
            .mode
            .and_then(|requested| resolve_output_mode(&output, requested))
            .map(|mode| mode.size)
            .or_else(|| current.map(|mode| mode.size));
        let transform = config
            .transform
            .map(to_smithay_transform)
            .unwrap_or_else(|| output.current_transform());
        let scale = config
            .scale
            .unwrap_or_else(|| output.current_scale().fractional_scale());
        let (base_x, base_y) = if mirror_detach_maps {
            // `configure_mirror`'s detach branch puts the sink immediately to
            // the right of its source's rectangle, or at the origin if the
            // source has no geometry. Validate the rectangle it will map.
            previous_mirror
                .as_deref()
                .and_then(|source| state.any_output_by_name(source))
                .and_then(|source| state.space.output_geometry(&source))
                .map(|geometry| {
                    (
                        geometry.loc.x.saturating_add(geometry.size.w),
                        geometry.loc.y,
                    )
                })
                .unwrap_or_default()
        } else if enables_transition {
            // `set_output_enabled` restores the remembered position or puts
            // the head to the right of everything already mapped, not at the
            // origin. Validate that placement rather than `(0, 0)`.
            state
                .output_memory
                .get(&config.name)
                .map(|saved| (saved.x, saved.y))
                .unwrap_or_else(|| {
                    let x = state
                        .space
                        .outputs()
                        .filter(|other| *other != &output)
                        .filter_map(|other| state.space.output_geometry(other))
                        .map(|geometry| geometry.loc.x.saturating_add(geometry.size.w))
                        .max()
                        .unwrap_or(0);
                    (x, 0)
                })
        } else if let Some(geometry) = state.space.output_geometry(&output) {
            (geometry.loc.x, geometry.loc.y)
        } else if let Some(remembered) = state.output_memory.get(&config.name) {
            (remembered.x, remembered.y)
        } else {
            (0, 0)
        };
        let x = config.x.unwrap_or(base_x);
        let y = config.y.unwrap_or(base_y);
        let inside =
            mode_size.is_some_and(|mode_size| projected_rect_ok(x, y, mode_size, transform, scale));
        if !inside {
            reject(
                state,
                "output.configure",
                "position is outside the accepted layout",
            );
            return;
        }
        // The rectangle is safe on its own; the desk it makes with the other
        // screens is what the shell allocates, and the shell is one buffer.
        // `x = 20000` is a legal coordinate and still puts a 21920-pixel-wide
        // surface beside a screen at zero — past `MAX_MODE_DIM`, past the
        // largest texture a GPU will take. Bounded here the same way
        // `apply_output_configuration` bounds it.
        if let Some(size) =
            mode_size.and_then(|mode_size| logical_size(mode_size, transform, scale))
        {
            let rects = state
                .space
                .outputs()
                .filter(|other| *other != &output)
                .filter_map(|other| state.space.output_geometry(other))
                .map(|geometry| {
                    (
                        geometry.loc.x,
                        geometry.loc.y,
                        geometry.size.w,
                        geometry.size.h,
                    )
                })
                .chain(std::iter::once((x, y, size.w, size.h)));
            if layout_extent(rects).is_some_and(|extent| !layout_extent_ok(extent)) {
                reject(
                    state,
                    "output.configure",
                    "the layout this position makes is larger than one frame",
                );
                return;
            }
        }
    }

    if config.mirror.is_some()
        && (config.enabled.is_some()
            || config.mode.is_some()
            || config.scale.is_some()
            || config.transform.is_some()
            || config.x.is_some()
            || config.y.is_some())
    {
        reject(
            state,
            "output.configure",
            "mirror must be configured separately from mode, scale, transform, position or power",
        );
        return;
    }
    if (config.mode.is_some() || config.scale.is_some() || config.transform.is_some())
        && (state.output_mirrors.contains_key(&config.name)
            || state
                .output_mirrors
                .values()
                .any(|source| source == &config.name))
    {
        reject(
            state,
            "output.configure",
            "detach this mirror group before changing mode, scale or transform",
        );
        return;
    }
    if (config.x.is_some() || config.y.is_some()) && state.output_mirrors.contains_key(&config.name)
    {
        reject(
            state,
            "output.configure",
            "a mirror sink has no independent logical position",
        );
        return;
    }
    // The sink's power is not its own either. `configure_mirror` took the head
    // out of the layout and away from its wl_output global, and both come back
    // only through the detach branch: `set_output_enabled` deliberately maps
    // nothing and creates no global for a head that is still in
    // `output_mirrors`. So a power change that got through here switched off a
    // screen that was still mirroring, and switching it back on returned a head
    // that is enabled, unmapped and has no wl_output global — a monitor no
    // client can name and the shell draws nothing on, with no way back short of
    // detaching. Refused, like the mode and position above, so the only way to
    // change a sink's power is to detach it first.
    if let Some(enabled) = config.enabled {
        if state.output_mirrors.contains_key(&config.name)
            && state.output_is_enabled(&output) != enabled
        {
            reject(
                state,
                "output.configure",
                "detach this mirror before changing its power",
            );
            return;
        }
    }
    // The last refusal, hoisted out of the `enabled` branch below so that
    // every `return` meaning "nothing happened" is above the point where the
    // change becomes provisional. A refused configuration that had already
    // armed a countdown would spend twelve seconds waiting to put back a
    // desktop nothing had moved.
    //
    // A desk with every output disabled is not a state anything can be
    // recovered from by pointing at a screen, which is why this is refused at
    // all — the same rule `apply_output_configuration` follows.
    let disabling_logical = state.space.outputs().any(|candidate| candidate == &output);
    // Count what is actually lit, not everything in `Space`: a stale dark head
    // the backend calls disabled may still be mapped, and must not count as a
    // surviving screen that lets the last lit display be switched off.
    let lit_logical = state
        .space
        .outputs()
        .filter(|candidate| state.output_is_enabled(candidate))
        .count();
    let has_surviving_mirror = state.output_mirrors.iter().any(|(sink, source)| {
        source == &config.name
            && state
                .any_output_by_name(sink)
                .is_some_and(|output| state.output_is_enabled(&output))
    });
    if config.enabled == Some(false)
        && disabling_logical
        && lit_logical <= 1
        && !has_surviving_mirror
    {
        reject(
            state,
            "output.configure",
            "refusing to turn off the only output left on",
        );
        return;
    }

    // A request that names nothing different from what the output is already
    // doing is not a reason to send `wl_output.done`, re-arrange the layers,
    // reset the DRM buffers if the shape moved, or tell every client the layout
    // changed. The first request for an output is never treated as a no-op
    // whatever it says: it is what introduces the head to the shell and
    // output-management clients, which a head that came up exactly as the file
    // asks still needs.
    let first_application = !state.output_configure_applied.contains(&config.name);
    if !mirror_changed
        && !first_application
        && output_configure_matches_live(state, &output, &config)
    {
        return;
    }

    // Everything above this point refuses or returns without doing anything;
    // everything below it changes the hardware. So this is where the change
    // becomes provisional and where the monitor is written down as one
    // somebody has an opinion about — after the last `return` that means
    // "nothing happened", and before the first line that means something did.
    //
    // Which fields count: a mode, a scale, a rotation, the power, a mirror
    // group change, or a geometry request that turns a dark head back on.
    // Those are the ones that can leave a person looking at a screen they can
    // no longer read the undo button on. A bare position on a head already on
    // cannot — a monitor moved in the layout is still showing what it showed
    // — so moving one does not start a countdown, and a panel dragging a
    // monitor about does not have to answer a dialog for every pixel of it.
    //
    // The snapshot is taken before the arm so that a refused mode or mirror
    // topology (below) can put back the state the apply had begun to change,
    // and the mirror change itself is applied after the snapshot so that an
    // unconfirmed attach or detach is undone by the countdown rather than
    // becoming the new baseline.
    let snapshot = OutputApplySnapshot::capture(state, &output);
    let risky = config.mode.is_some()
        || config.scale.is_some()
        || config.transform.is_some()
        || config.enabled.is_some()
        || auto_enable
        || mirror_changed;
    let mut armed_revert_here = false;
    if !state.output_config_replay {
        if risky {
            armed_revert_here = !snapshot.revert_was_armed;
            state.arm_output_revert();
        }
        state.output_settings_touched.insert(config.name.clone());
    }
    if let Some(source) = config.mirror.as_deref() {
        if let Err(e) = state.configure_mirror(&output, Some(source)) {
            rollback_output_configure(state, &output, &snapshot, armed_revert_here);
            reject(state, "output.configure", &e);
            return;
        }
    }

    // Turning a screen off, which this request has documented since it was
    // written and never did.
    //
    // `enabled` is parsed, listed in docs/ipc.md, and was read by nothing —
    // `grep -c config.enabled` came back zero. So asking the compositor to
    // switch a monitor off over its own control socket did nothing at all and
    // reported success. The wlr-output-management path has always honoured it,
    // which is why this went unnoticed: every tool that turns a screen off
    // uses that protocol, and the one place the compositor offers the same
    // thing itself quietly ignored it.
    //
    // The last one on is refused, matching `apply_output_configuration` — that
    // check is a few lines above rather than here, so that a refusal cannot
    // leave a revert armed behind it.
    if let Some(enabled) = config.enabled {
        if !enabled {
            // Written down before the unmap, not after: `remember_output`
            // reads the position out of the space, and once the output is
            // unmapped there is nothing left to read — the memory is the only
            // record of where it goes when it is turned back on.
            state.remember_output(&output);
            state.set_output_enabled(&output, false);
            // Nothing below applies to a screen that is off, and a mode or a
            // position for one is not an error worth reporting either. What
            // does apply is the tail every applied configuration runs on the
            // management path, which the early return here used to skip: the
            // windows it carried were never put back anywhere, output-management
            // clients kept heads describing a screen that had gone dark, and
            // the frame that showed the desktop without it was never asked
            // for.
            state.remap_placed_views();
            state.notify_output_layout();
            state.advertise_outputs();
            state.needs_render = true;
            state.output_configure_applied.insert(config.name.clone());
            return;
        }
        state.set_output_enabled(&output, enabled);
        // The returning head, symmetrical with the disable branch above —
        // and the same tail the management path runs (`apply_output_configuration`
        // ends in `remap_placed_views` for both directions, because a window
        // is in the space at the rectangle the shell gave it and the shell
        // never re-sends an unchanged one). Without this, placed views stayed
        // where the disable left them: their elements still in the space (an
        // unmapped output detaches the output, not the windows on it), but
        // never re-mapped at their boxes, restacked, or re-announced to the
        // foreign-toplevel lists — the shell drew their frames on the
        // returning head while the windows sat unmapped on it. The skip at
        // `output_configure_matches_live` already covers the config that names
        // nothing different; this is about the one that changed the power.
        state.remap_placed_views();
    } else if auto_enable {
        // A geometry request on a head that is switched off maps it back into
        // the space in the tail below. Enable it first, with the same
        // bookkeeping an explicit `enabled: true` runs, so it is a lit head in
        // `Space` rather than a dark one the last-output guard counts.
        state.set_output_enabled(&output, true);
        state.remap_placed_views();
    }

    if let Some(mode) = config.vrr.or(config.adaptive_sync.map(|enabled| {
        if enabled {
            viewport_ipc::event::VrrMode::Always
        } else {
            viewport_ipc::event::VrrMode::Off
        }
    })) {
        state.output_vrr.insert(config.name.clone(), mode);
        state.output_vrr_wanted.remove(&config.name);
        // A new policy is a change to the state a refused `use_vrr` was
        // measured under, so the backoff that refusal stamped has to go with
        // the record it was guarding. Every other removal of the wanted entry
        // clears it beside the removal — a modeset and an enable toggle in
        // `ViewportState`, an unplug in `output_removed` — and this one used
        // not to: a head that refused its previous policy skipped the new
        // request until the five-second clock ran out, and `output_vrr_effective`
        // kept answering `notify_output_layout` with the pre-change result for
        // that window.
        if let Some(surface) = state
            .udev
            .as_mut()
            .and_then(|udev| udev.surfaces_mut().find(|s| s.output == output))
        {
            surface.vrr_retry_at = None;
        }
        state.needs_render = true;
    }

    // Prefer an exact modeline the display advertised; fall back to a custom
    // mode so unusual panels stay configurable. The fallback needs a refresh:
    // the kernel takes a whole modeline, and a custom mode with none of its
    // own was a silent no-op waiting to be programmed.
    let mode = config
        .mode
        .and_then(|requested| resolve_output_mode(&output, requested));

    // Refused above when non-positive, so what is left is taken as given.
    let scale = config.scale.map(Scale::Fractional);
    let transform = config.transform.map(to_smithay_transform);
    // Said out loud, because a rotated output has three sizes that must agree
    // and only one of them is visible from any given place: the mode the panel
    // is driven at, the logical rectangle the layout gives it, and the page the
    // shell draws that rectangle into. A picture that comes out wrong on
    // rotation is one of the three not having moved.
    if let Some(transform) = transform {
        tracing::info!("{}: transform {transform:?}", output.name());
    }

    // The description fields first: a transform or a scale is part of the
    // shape the mode is arranged into, so it has to be in place before
    // `set_output_mode` re-arranges the layer map. The mode itself is not
    // passed here — `set_output_mode` is the one routine that programs the
    // CRTC, and `change_current_state` alone moves what every client is told
    // while a real panel keeps scanning out the old resolution.
    if transform.is_some() || scale.is_some() {
        output.change_current_state(None, transform, scale, None);
    }
    if let Some(mode) = mode {
        // The CRTC is the last word on a mode, and `set_output_mode` says
        // whether it took it. Discarding that answer marked the refused
        // mode preferred and recorded the head as configured below, so the
        // failed modeset reported success and was never retried — unlike
        // `apply_output_configuration`, which fails the whole configuration.
        // A refusal here rejects the request instead: the mode is not made
        // preferred, the head is not recorded as configured, and the
        // clients are told through the rejection rather than a layout that
        // never landed. Everything above this point — the enabled head, the
        // VRR policy, the transform/scale description, the armed revert and
        // the touched mark — is put back before the refusal, so a display that
        // refuses the mode leaves no half-applied state and no countdown
        // waiting to undo a change that never happened.
        if !state.set_output_mode(&output, mode) {
            rollback_output_configure(state, &output, &snapshot, armed_revert_here);
            reject(
                state,
                "output.configure",
                &format!(
                    "{}: the display refused the mode {}x{}@{}",
                    output.name(),
                    mode.size.w,
                    mode.size.h,
                    mode.refresh
                ),
            );
            return;
        }
        output.set_preferred(mode);
    }

    // The layer map holds the output's shape from when it was last arranged,
    // and everything reserved against it — a bar's exclusive zone, and the
    // area left over for windows. A mode change or a rotation makes all of
    // that the wrong shape, and nothing else recomputes it.
    //
    // Rotating a monitor without this left the usable area landscape on a
    // portrait screen: the shell was told the output was 1440x2560 and that
    // windows could use 2560x1440 of it, so it laid out a desktop wider than
    // the screen and half of it fell off the side.
    if mode.is_none() && (transform.is_some() || scale.is_some()) {
        // `set_output_mode` has already re-arranged an output whose mode
        // changed, with the transform and scale above in place. This is what
        // arranges a transform or scale on its own.
        let current = state.space.output_geometry(&output).unwrap_or_default();
        let x = config.x.unwrap_or(current.loc.x);
        let y = config.y.unwrap_or(current.loc.y);
        state.map_output_at(&output, (x, y));
        state.output_reshaped(&output);
    } else if config.x.is_some() || config.y.is_some() {
        let current = state.space.output_geometry(&output).unwrap_or_default();
        let x = config.x.unwrap_or(current.loc.x);
        let y = config.y.unwrap_or(current.loc.y);
        state.map_output_at(&output, (x, y));
    }

    // Where this monitor goes when it is plugged in again. Asked for rather
    // than drifted into, which is the only kind of arrangement worth restoring
    // — so a request that named no position refreshes the mode, the scale and
    // the rotation and leaves the position it remembered alone. The live
    // rectangle is the backend's invented placement while a monitor is being
    // brought back up, and writing that down is how one wake's ordering
    // accident became the arrangement every later wake restored.
    if crate::state::names_a_position(config.x, config.y) {
        state.remember_output(&output);
    } else {
        state.remember_output_shape(&output);
    }
    state.notify_output_layout();
    state.advertise_outputs();
    state.needs_render = true;
    state.output_configure_applied.insert(config.name.clone());
    if !risky
        && !state.output_config_replay
        && state
            .output_revert
            .as_deref()
            .is_none_or(|changes| !changes.iter().any(|c| c.name == config.name))
        && state
            .output_revert_mirrors
            .as_ref()
            .is_none_or(|mirrors| !mirrors.contains_key(&config.name))
    {
        state
            .saved_output_overlays
            .insert(config.name.clone(), state.output_overlay_for(&output));
    }
}

/// What the shell is told an output is turned to.
///
/// It was `Normal` unconditionally, which is a rotated monitor described to
/// the shell as though it were not.
pub fn from_smithay_transform(transform: SmithayTransform) -> Transform {
    match transform {
        SmithayTransform::Normal => Transform::Normal,
        SmithayTransform::_90 => Transform::_90,
        SmithayTransform::_180 => Transform::_180,
        SmithayTransform::_270 => Transform::_270,
        SmithayTransform::Flipped => Transform::Flipped,
        SmithayTransform::Flipped90 => Transform::Flipped90,
        SmithayTransform::Flipped180 => Transform::Flipped180,
        SmithayTransform::Flipped270 => Transform::Flipped270,
    }
}

fn to_smithay_transform(transform: Transform) -> SmithayTransform {
    match transform {
        Transform::Normal => SmithayTransform::Normal,
        Transform::_90 => SmithayTransform::_90,
        Transform::_180 => SmithayTransform::_180,
        Transform::_270 => SmithayTransform::_270,
        Transform::Flipped => SmithayTransform::Flipped,
        Transform::Flipped90 => SmithayTransform::Flipped90,
        Transform::Flipped180 => SmithayTransform::Flipped180,
        Transform::Flipped270 => SmithayTransform::Flipped270,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use smithay::output::{PhysicalProperties, Subpixel};
    use smithay::reexports::calloop::EventLoop;
    use smithay::reexports::wayland_server::Display;

    /// One 1920x1080 head called `name`, mapped into the space at `at`.
    fn add_head(state: &mut ViewportState, name: &str, at: (i32, i32)) -> Output {
        let output = Output::new(
            name.to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Viewport".to_owned(),
                model: "Unit".to_owned(),
                serial_number: String::new(),
            },
        );
        let mode = OutputMode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(SmithayTransform::Normal),
            Some(Scale::Integer(1)),
            Some(at.into()),
        );
        output.set_preferred(mode);
        state.map_output_at(&output, at);
        output
    }

    /// One live state with a single 1920x1080 head mapped at the origin — the
    /// least a request needs to be servable. The event loop is returned with it
    /// because the state holds nothing but its handle, and a deadline armed on a
    /// handle whose loop has been dropped is not the code under test.
    fn state_with_a_head() -> (EventLoop<'static, ViewportState>, ViewportState, Output) {
        let mut event_loop: EventLoop<'static, ViewportState> =
            EventLoop::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        let output = add_head(&mut state, "UNIT-1", (0, 0));
        (event_loop, state, output)
    }

    fn configure(mode: Option<ModeRequest>, x: Option<i32>) -> OutputConfigure {
        OutputConfigure {
            name: "UNIT-1".to_owned(),
            enabled: None,
            mode,
            scale: None,
            transform: None,
            adaptive_sync: None,
            vrr: None,
            mirror: None,
            x,
            y: None,
        }
    }

    /// Re-enabling a head through `output.configure` re-places placed views,
    /// the way disabling does and the management path does.
    ///
    /// A window is in the space at the rectangle the shell gave it, and the
    /// shell never re-sends an unchanged one — so a head that comes back
    /// through this path left every placed view where the disable put it:
    /// never re-mapped at its box, never restacked, never re-announced to the
    /// foreign-toplevel lists, while the shell drew its frame on the returning
    /// head anyway. The disable branch remaps, and
    /// `apply_output_configuration` remaps for both directions; the enable
    /// branch only called `set_output_enabled`.
    ///
    /// No elements are in the space to observe in this fixture, so — like the
    /// CRTC-path guard below — this pins both branches in the source. The
    /// disable branch's re-placement is the control: it has to still be
    /// there, so the enable assertion cannot pass because remapping stopped
    /// happening at all.
    #[test]
    fn re_enabling_an_output_through_output_configure_replaces_its_views() {
        let source = include_str!("output.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub(super) fn output_configure(state: &mut ViewportState, config: OutputConfigure) {")
            .expect("output_configure in output.rs");
        let rest = &source[start..];
        let end = rest.find("\n/// ").expect("the end of output_configure");
        let body = &rest[..end];

        let enables = body
            .find("state.set_output_enabled(&output, enabled);")
            .expect("the enable branch");
        assert!(
            body[..enables].contains("state.remap_placed_views();"),
            "the disable branch's re-placement is the control: it has to still be there"
        );
        let tail = &body[enables..];
        let remapped = tail
            .find("state.remap_placed_views();")
            .expect("the enable branch remaps");
        // In the enable branch itself — before the mode tail that runs for
        // every applied configuration — not somewhere further down.
        let mode_tail = tail
            .find("if let Some(mode) = config.vrr")
            .expect("the mode tail after the enabled branch");
        assert!(
            remapped < mode_tail,
            "the re-placement belongs to the enable, before the mode tail"
        );
    }

    /// `999x999@0` names no modeline: the output never advertised that size,
    /// and a custom mode cannot be built without a rate. It used to pass every
    /// check, arm the twelve-second revert and then apply nothing at all — the
    /// countdown warned "no output.confirm within 12s" and re-applied a desktop
    /// nothing had moved, while the head was written down as configured.
    #[test]
    fn a_mode_that_resolves_to_nothing_is_refused_rather_than_armed() {
        let (_loop, mut state, output) = state_with_a_head();
        let live = output.current_mode().expect("the head carries a mode");

        output_configure(
            &mut state,
            configure(
                Some(ModeRequest {
                    width: 999,
                    height: 999,
                    refresh: 0,
                }),
                None,
            ),
        );

        assert_eq!(
            output.current_mode(),
            Some(live),
            "a request that names nothing must leave the mode alone"
        );
        assert!(
            state.output_revert.is_none(),
            "a request that applies nothing must not arm the twelve-second revert"
        );
        assert!(
            state.output_settings_touched.is_empty(),
            "nothing was applied, so the head is not one somebody has an opinion about"
        );
        assert!(
            !state.output_configure_applied.contains("UNIT-1"),
            "nothing was applied, so the head must not be recorded as configured"
        );
    }

    /// The same mode beside a position that *would* land: the request is
    /// refused whole rather than half-applied, the way every other per-field
    /// bound in this path is. Reached on a head that is past its first
    /// application, where the no-op check cannot cover for it.
    #[test]
    fn a_mode_that_resolves_to_nothing_refuses_the_position_beside_it() {
        let (_loop, mut state, output) = state_with_a_head();

        // One real configuration first, so this is not the head's first
        // application — that path applies whatever it is given.
        output_configure(
            &mut state,
            configure(
                Some(ModeRequest {
                    width: 1920,
                    height: 1080,
                    refresh: 0,
                }),
                None,
            ),
        );
        state.confirm_output_revert();
        assert!(state.output_configure_applied.contains("UNIT-1"));

        output_configure(
            &mut state,
            configure(
                Some(ModeRequest {
                    width: 999,
                    height: 999,
                    refresh: 0,
                }),
                Some(640),
            ),
        );

        assert_eq!(
            state
                .space
                .output_geometry(&output)
                .map(|geometry| geometry.loc),
            Some((0, 0).into()),
            "a refused request must not move the output"
        );
        assert!(
            state.output_revert.is_none(),
            "a refused request must not arm the twelve-second revert"
        );
    }

    /// The shell's buffer is the whole layout, so a position has to be judged
    /// by what it does to the desk's extent and not only by where it puts one
    /// screen. UNIT-2 shot from x=1000 to x=20000 is inside every coordinate
    /// bound in the tree — `|20000| + 1920` is 21920, far below
    /// `MAX_LAYOUT_COORD` — and still asks for a 21920-pixel-wide dmabuf
    /// beside UNIT-1, which no GPU will allocate.
    #[test]
    fn output_configure_refuses_a_position_the_frame_cannot_span() {
        use crate::handlers::test_client::Harness;
        use smithay::output::{Mode, PhysicalProperties, Subpixel};

        let mut h = Harness::new("output-configure-extent");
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
            Some(SmithayTransform::Normal),
            None,
            Some((1000, 0).into()),
        );
        second.set_preferred(mode);
        h.state.map_output_at(&second, (1000, 0));

        let request = |x: i32| OutputConfigure {
            name: "UNIT-2".to_owned(),
            enabled: None,
            mode: None,
            scale: None,
            transform: None,
            adaptive_sync: None,
            vrr: None,
            mirror: None,
            x: Some(x),
            y: None,
        };
        output_configure(&mut h.state, request(20_000));
        assert_eq!(
            h.state
                .space
                .output_geometry(&second)
                .map(|geometry| geometry.loc.x),
            Some(1000),
            "the position was refused, so UNIT-2 must not have moved: the desk \
             would be 21920 pixels wide"
        );

        output_configure(&mut h.state, request(1920));
        assert_eq!(
            h.state
                .space
                .output_geometry(&second)
                .map(|geometry| geometry.loc.x),
            Some(1920),
            "a 3840x1080 desk is not a layout worth refusing"
        );
    }

    /// The shell's `output.configure` used to call `change_current_state` with
    /// the mode and nothing else. On udev that moves what every client is told
    /// and leaves the CRTC scanning out whatever it was driving, so the panel
    /// mode dropdown, `viewport msg -t output.configure --mode ...` and a
    /// config-reload mode change were all silent no-ops on real hardware.
    ///
    /// The fix is that this path delegates to the same `set_output_mode` that
    /// wlr-output-management uses. A DRM rig is not available in a unit test,
    /// so — like the lock-surface walks in `state/frame_barriers.rs` — the
    /// invariant is checked against the source the path is written in.
    #[test]
    fn output_configure_programs_a_mode_through_the_shared_crtc_path() {
        let source = include_str!("output.rs");
        let start = source
            .find("fn output_configure(state: &mut ViewportState, config: OutputConfigure) {")
            .expect("output_configure in output.rs");
        let rest = &source[start..];
        let end = rest.find("\n}\n").expect("the end of output_configure");
        let body = &rest[..end];

        assert!(
            body.contains("state.set_output_mode(&output, mode)"),
            "output.configure must program a mode through ViewportState::set_output_mode"
        );
        assert!(
            body.contains("change_current_state(None"),
            "the mode travels through set_output_mode; change_current_state must not carry it again"
        );

        let outputs = include_str!("../state/outputs.rs");
        assert!(
            outputs.contains("pub(crate) fn set_output_mode("),
            "set_output_mode has to be reachable from apply/output.rs"
        );
    }

    /// A position inside the coordinate bound is not a rectangle inside it,
    /// and the refresh ceiling has to be the one `set_custom_mode` enforces.
    /// Checked against the source, as with the CRTC path above: the two
    /// configuration paths share predicates in `output_management.rs`, and
    /// this pins that neither path keeps a copy of its own.
    #[test]
    fn output_configure_shares_the_output_management_bounds() {
        let source = include_str!("output.rs");
        let start = source
            .find("fn output_configure(state: &mut ViewportState, config: OutputConfigure) {")
            .expect("output_configure in output.rs");
        let rest = &source[start..];
        let end = rest.find("\n/// ").expect("the end of output_configure");
        let body = &rest[..end];

        assert!(
            body.contains("projected_rect_ok(x, y, mode_size, transform, scale)"),
            "a named position must be checked as the projected rectangle, \
             not only as a coordinate"
        );
        assert!(
            body.contains("MAX_CUSTOM_REFRESH"),
            "the refresh ceiling must be the shared MAX_CUSTOM_REFRESH"
        );
        assert!(
            !body.contains("10_000_000"),
            "a second refresh ceiling would let the paths disagree"
        );
    }

    /// A mirror sink's power is not its own to change.
    ///
    /// `configure_mirror` takes the sink out of the space and hands back its
    /// wl_output global, and `set_output_enabled` restores neither while the
    /// head is still in `output_mirrors` — deliberately, because a sink must
    /// not be mapped into the layout or advertised as a screen of its own.
    /// So a power request that reached the sink switched it off while it kept
    /// its mirror entry, and switching it back on then returned a head that
    /// is enabled, absent from the layout and with no wl_output global: a
    /// screen no client can name and nothing draws on. Detaching is the only
    /// thing that puts both facts back, so a power change has to wait for it,
    /// exactly as a mode, scale or transform change does.
    ///
    /// A headless pair is the whole fixture: `output_is_enabled` is the
    /// headless `disabled` set, two virtual outputs carry the matching mode
    /// `configure_mirror` requires, and the globals are read from the one
    /// registry both backends share.
    #[test]
    fn a_mirror_sinks_power_is_refused_until_the_mirror_is_detached() {
        fn globals(state: &ViewportState) -> std::collections::HashMap<String, usize> {
            // Only the names matter here; the ids are what `remove_global`
            // needs and are not this test's business.
            state
                .output_globals
                .keys()
                .map(|name| (name.clone(), 0usize))
                .collect()
        }
        fn power(state: &mut ViewportState, name: &str, enabled: bool) {
            crate::apply::apply(
                state,
                viewport_ipc::Request::OutputConfigure(OutputConfigure {
                    name: name.to_owned(),
                    enabled: Some(enabled),
                    mode: None,
                    scale: None,
                    transform: None,
                    adaptive_sync: None,
                    vrr: None,
                    mirror: None,
                    x: None,
                    y: None,
                }),
            );
        }

        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let source = crate::headless::add(&mut state).expect("a virtual source");
        let sink = crate::headless::add(&mut state).expect("a virtual sink");
        let source_output = state.any_output_by_name(&source).expect("the source");
        let sink_output = state.any_output_by_name(&sink).expect("the sink");
        state
            .configure_mirror(&sink_output, Some(&source))
            .expect("two virtual heads of one mode mirror");

        // What mirroring a head does to it: out of the layout, and its
        // wl_output global handed back. The source is the desktop; the sink
        // only shows what it shows.
        assert!(state.space.output_geometry(&source_output).is_some());
        assert!(state.space.output_geometry(&sink_output).is_none());
        assert!(!globals(&state).contains_key(&sink));

        // A power change on the sink is refused, because it cannot be undone
        // from here: the sink is still mirroring, so re-enabling it would skip
        // both the map and the global.
        power(&mut state, &sink, false);

        assert!(
            state.output_is_enabled(&sink_output),
            "a mirror sink was switched off while it still mirrors"
        );
        assert_eq!(state.output_mirrors.get(&sink), Some(&source));
        assert!(state.space.output_geometry(&sink_output).is_none());

        // Detaching is what makes its power its own: the head comes back into
        // the layout with a global, and the same request then applies.
        state
            .configure_mirror(&sink_output, None)
            .expect("the sink detaches");
        assert!(state.space.output_geometry(&sink_output).is_some());
        assert!(globals(&state).contains_key(&sink));

        power(&mut state, &sink, false);
        assert!(
            !state.output_is_enabled(&sink_output),
            "a detached head's power is its own and must still be honoured"
        );
    }

    /// A refused CRTC mode must not be made preferred, must not be recorded
    /// as configured, and must not report success — the shell path used to
    /// discard `set_output_mode`'s answer, so `set_preferred` and
    /// `output_configure_applied` recorded a mode the panel never scanned.
    ///
    /// Programming cannot run without a DRM rig in a unit test (the modal
    /// comment in `output_configure_programs_a_mode_through_the_shared_crtc_path`
    /// says why), so the wiring is pinned on the source, with comments
    /// stripped so prose quoting the lines cannot satisfy it: the answer is
    /// inspected, the refusal rejects and returns before either record, and
    /// `set_preferred` runs only after it.
    #[test]
    fn a_refused_mode_is_rejected_not_made_preferred_or_recorded() {
        fn strip_line_comments(source: &str) -> String {
            source
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        let source = include_str!("output.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn output_configure(state: &mut ViewportState, config: OutputConfigure) {")
            .expect("output_configure in output.rs");
        let rest = &source[start..];
        let end = rest.find("\n/// ").expect("the end of output_configure");
        let body = strip_line_comments(&rest[..end]);

        let refused = body
            .find("if !state.set_output_mode(&output, mode)")
            .expect("the CRTC answer must be inspected, not discarded");
        let preferred = body
            .find("output.set_preferred(mode);")
            .expect("the mode becomes preferred after a successful programme");
        let recorded = body
            .rfind("output_configure_applied.insert(config.name.clone());")
            .expect("the head is recorded as configured at the tail");
        assert!(
            refused < preferred && preferred < recorded,
            "the refusal must reject and return before the mode is made preferred \
             and before the head is recorded as configured"
        );
        let block = &body[refused..preferred];
        assert!(
            block.contains("reject(") && block.contains("return;"),
            "a refused mode rejects the request rather than reporting the layout landed"
        );
    }

    /// A new VRR policy is a change to the state a refused `use_vrr` was
    /// measured under, so the backoff clock that refusal stamped has to be
    /// cleared with the wanted record beside it.
    ///
    /// `ViewportState::update_output_vrr` returns early while
    /// `Surface::vrr_retry_at` is still in the future, and a refusal is
    /// deliberately not recorded in `output_vrr_wanted` — so a head that had
    /// refused the policy it used to have skipped the newly requested one for
    /// up to `udev::VRR_REFUSAL_BACKOFF` (five seconds), and
    /// `output_vrr_effective` kept answering `notify_output_layout` with the
    /// pre-change result for that window. Every other removal of the wanted
    /// entry in `state/outputs.rs` — the modeset, the enable toggle, the
    /// unplug — clears the clock beside it; this path is the one that did not.
    ///
    /// The policy landing on the map is real and checked here. Clearing the
    /// backoff cannot be: it needs a `Surface`, and a `Surface` needs a DRM
    /// CRTC. That half is pinned on the source with comments stripped, as the
    /// refused-mode guard above does, and the placement is pinned to the
    /// branch itself rather than to the function at large.
    #[test]
    fn a_vrr_policy_change_over_output_configure_clears_the_refusal_backoff() {
        fn strip_line_comments(source: &str) -> String {
            source
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        }

        let (_loop, mut state, _output) = state_with_a_head();
        let mut request = configure(None, None);
        request.vrr = Some(viewport_ipc::event::VrrMode::Always);
        output_configure(&mut state, request);

        assert_eq!(
            state.output_vrr.get("UNIT-1"),
            Some(&viewport_ipc::event::VrrMode::Always),
            "the per-head policy is what the frame path asks for, so it has to be recorded"
        );
        assert!(
            !state.output_vrr_wanted.contains_key("UNIT-1"),
            "the wanted record means \"already in force\": clearing it is what makes the \
             next frame ask, and it is the change this test's second half is about"
        );

        let source = include_str!("output.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn output_configure(state: &mut ViewportState, config: OutputConfigure) {")
            .expect("output_configure in output.rs");
        let rest = &source[start..];
        let end = rest.find("\n/// ").expect("the end of output_configure");
        let body = strip_line_comments(&rest[..end]);

        let removed = body
            .find("state.output_vrr_wanted.remove(&config.name);")
            .expect("the policy branch drops the wanted record for the head");
        let branch = &body[removed..];
        let cleared = branch.find("surface.vrr_retry_at = None;");
        let rendered = branch
            .find("state.needs_render = true;")
            .expect("the policy branch asks for a frame");
        assert!(
            cleared.is_some_and(|at| at < rendered),
            "a new VRR policy must clear the refusal backoff beside the wanted-record \
             removal: without it the next frame returns early on a clock the old policy \
             stamped, and the new policy is not asked until the backoff runs out"
        );
        let clear = &branch[..cleared.expect("checked just above")];
        let surfaces = clear
            .rfind("udev.surfaces_mut()")
            .expect("the backoff lives on the surface, so it is the surface's clock cleared");
        assert!(
            clear[surfaces..].contains("s.output == output"),
            "the clock cleared has to be this head's surface, not whichever one comes first"
        );
    }

    /// A configure that names no position keeps the rectangle the desk was
    /// arranged at, rather than writing down the backend's invented placement.
    ///
    /// The mode, scale and rotation requests are the ones that arrive while a
    /// monitor is being brought back up, and the live rectangle at that moment
    /// is whatever the backend last put there. Writing it down turns one wake's
    /// connector ordering into the arrangement every later wake restores. Run
    /// against a live head, not pinned on the source: the head is moved the way
    /// a rescan moves it, and the remembered rectangle is read back.
    #[test]
    fn a_configure_without_a_position_keeps_the_remembered_rectangle() {
        let (_loop, mut state, output) = state_with_a_head();
        state.remember_output(&output);
        assert_eq!(
            state
                .output_memory
                .get("UNIT-1")
                .map(|saved| (saved.x, saved.y)),
            Some((0, 0)),
            "the head is arranged at the origin and that is what is remembered"
        );

        // The backend moves the head — the invented placement a rescan leaves
        // behind — and a request about its shape, naming no position, arrives
        // before anything re-arranges the desk.
        state.map_output_at(&output, (640, 0));
        assert_eq!(
            state
                .space
                .output_geometry(&output)
                .map(|geometry| geometry.loc),
            Some((640, 0).into())
        );
        let mut request = configure(None, None);
        request.vrr = Some(viewport_ipc::event::VrrMode::Off);
        output_configure(&mut state, request);

        assert_eq!(
            state
                .output_memory
                .get("UNIT-1")
                .map(|saved| (saved.x, saved.y)),
            Some((0, 0)),
            "a request that names no position must not write the live rectangle \
             down as the arrangement"
        );
    }

    /// A head that is switched off leaves the layout, so `output_by_name` no
    /// longer sees it. `output.configure` has to reach it anyway, or nothing
    /// can turn it back on: the settings dialog and
    /// `viewport msg -t output.configure --enabled` both come through here.
    ///
    /// A headless pair is the fixture: switching a plain `Output` in a unit
    /// test off unmaps it from the space, and that is the only thing that
    /// remembers it — so it is not a head any backend can be asked about. A
    /// virtual head lives in `headless.outputs`, which is what
    /// `any_output_by_name` falls back to, exactly as a DRM surface does on
    /// udev.
    #[test]
    fn a_disabled_head_can_be_configured_back_on() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let name = crate::headless::add(&mut state).expect("a virtual head");
        // A second one, because turning off the only output left on is
        // refused on purpose — there would be no way back to a screen.
        let _second = crate::headless::add(&mut state).expect("a second virtual head");
        let output = state.any_output_by_name(&name).expect("the head");

        let power = |enabled: bool| OutputConfigure {
            name: name.clone(),
            enabled: Some(enabled),
            mode: None,
            scale: None,
            transform: None,
            adaptive_sync: None,
            vrr: None,
            mirror: None,
            x: None,
            y: None,
        };

        output_configure(&mut state, power(false));
        assert!(
            !state.output_is_enabled(&output),
            "the head is switched off"
        );
        assert!(
            state.space.output_geometry(&output).is_none(),
            "a disabled head is out of the layout"
        );
        assert!(
            state.any_output_by_name(&name).is_some(),
            "a head that is off must still be reachable by name, or nothing can \
             turn it back on"
        );

        output_configure(&mut state, power(true));
        assert!(state.output_is_enabled(&output), "the head comes back on");
        assert!(
            state.space.output_geometry(&output).is_some(),
            "and back into the layout, at the rectangle it was remembered at"
        );
    }

    /// A geometry request on a switched-off head maps it back into `Space`.
    /// It has to enable the head on the way: mapping it while the backend
    /// still calls it disabled left a dark output in `Space`, and the
    /// last-output guard counts `Space` outputs — so the one lit display
    /// could then be switched off, leaving every screen dark.
    #[test]
    fn a_geometry_configure_on_a_disabled_head_enables_it_rather_than_mapping_it_dark() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let first = crate::headless::add(&mut state).expect("a virtual head");
        let second = crate::headless::add(&mut state).expect("a second virtual head");
        let first_output = state.any_output_by_name(&first).expect("the first head");
        let second_output = state.any_output_by_name(&second).expect("the second head");
        let request = |name: &str, enabled: Option<bool>, scale: Option<f64>| OutputConfigure {
            name: name.to_owned(),
            enabled,
            mode: None,
            scale,
            transform: None,
            adaptive_sync: None,
            vrr: None,
            mirror: None,
            x: None,
            y: None,
        };

        output_configure(&mut state, request(&first, Some(false), None));
        state.confirm_output_revert();
        assert!(!state.output_is_enabled(&first_output));
        assert!(state.space.output_geometry(&first_output).is_none());

        // `enabled: None` plus a geometry field: the head is mapped back into
        // `Space`, so it has to be enabled rather than left dark in it.
        output_configure(&mut state, request(&first, None, Some(2.0)));
        assert!(
            state.output_is_enabled(&first_output),
            "a geometry configure must not leave the head dark in the space"
        );
        assert!(
            state.space.output_geometry(&first_output).is_some(),
            "the geometry configure maps the head it enabled"
        );
        assert_eq!(
            state
                .space
                .outputs()
                .filter(|output| !state.output_is_enabled(output))
                .count(),
            0,
            "no disabled head may sit in the space inflating the last-output count"
        );

        // With two genuinely lit heads, disabling one is allowed; the last
        // one still stays on.
        output_configure(&mut state, request(&second, Some(false), None));
        assert!(!state.output_is_enabled(&second_output));
        output_configure(&mut state, request(&first, Some(false), None));
        assert!(
            state.output_is_enabled(&first_output),
            "the last lit output must be refused even after a geometry configure on the other head"
        );
    }

    /// Even if a stale dark head is left mapped in `Space` (the state the
    /// geometry configure above used to create), the last-output guard counts
    /// lit outputs rather than `Space` members, so it still refuses to turn
    /// off the only screen that is actually on.
    #[test]
    fn a_dark_head_left_in_the_space_does_not_let_the_last_lit_output_be_switched_off() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let first = crate::headless::add(&mut state).expect("a virtual head");
        let second = crate::headless::add(&mut state).expect("the lit virtual head");
        let first_output = state.any_output_by_name(&first).expect("the first head");
        let second_output = state.any_output_by_name(&second).expect("the second head");
        // Leave the first head mapped while marking it disabled, as the old
        // geometry path did.
        state
            .headless
            .as_mut()
            .expect("headless")
            .disabled
            .insert(first.clone());
        assert!(!state.output_is_enabled(&first_output));
        assert!(state.space.outputs().any(|output| output == &first_output));

        output_configure(
            &mut state,
            OutputConfigure {
                name: second.clone(),
                enabled: Some(false),
                mode: None,
                scale: None,
                transform: None,
                adaptive_sync: None,
                vrr: None,
                mirror: None,
                x: None,
                y: None,
            },
        );

        assert!(
            state.output_is_enabled(&second_output),
            "a dark head left in Space must not count as the surviving lit screen"
        );
    }

    /// A refused modeset has to put back everything the request touched before
    /// `set_output_mode` answered: transform, scale, VRR bookkeeping, enabled
    /// state, the touched mark and the provisional revert arm. The rollback
    /// itself is exercised here; the wiring to the refusal is pinned on the
    /// source beside it because a CRTC refusal cannot be produced headlessly.
    #[test]
    fn a_refused_mode_rolls_back_partial_mutations_and_disarms_its_revert() {
        let (_loop, mut state, output) = state_with_a_head();
        let snapshot = OutputApplySnapshot::capture(&state, &output);
        assert!(!snapshot.revert_was_armed);

        // What `output_configure` has done by the time the CRTC says no.
        state.arm_output_revert();
        state.output_settings_touched.insert("UNIT-1".to_owned());
        output.change_current_state(
            None,
            Some(SmithayTransform::_90),
            Some(Scale::Fractional(2.0)),
            None,
        );
        state
            .output_vrr
            .insert("UNIT-1".to_owned(), viewport_ipc::event::VrrMode::Always);
        state.output_vrr_wanted.insert("UNIT-1".to_owned(), true);
        rollback_output_configure(&mut state, &output, &snapshot, true);

        assert_eq!(
            output.current_transform(),
            snapshot.transform,
            "a refused mode leaves the output described as it was"
        );
        assert_eq!(
            output.current_scale().fractional_scale(),
            snapshot.scale.fractional_scale(),
            "a refused mode restores the scale description"
        );
        assert!(!state.output_vrr.contains_key("UNIT-1"));
        assert!(!state.output_vrr_wanted.contains_key("UNIT-1"));
        assert!(
            state.output_settings_touched.is_empty(),
            "a refused configure is not something the head was configured with"
        );
        assert!(state.output_revert.is_none());
        assert!(state.output_revert_prior_touched.is_none());
        assert!(state.output_revert_mirrors.is_none());

        // And the wiring: the refusal block must call the rollback before
        // rejecting and returning.
        fn strip_line_comments(source: &str) -> String {
            source
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        let source = include_str!("output.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn output_configure(state: &mut ViewportState, config: OutputConfigure) {")
            .expect("output_configure in output.rs");
        let rest = &source[start..];
        let end = rest.find("\n/// ").expect("the end of output_configure");
        let body = strip_line_comments(&rest[..end]);
        let refused = body
            .find("if !state.set_output_mode(&output, mode)")
            .expect("the CRTC refusal");
        let preferred = body
            .find("output.set_preferred(mode);")
            .expect("the preferred mode after a successful programme");
        let block = &body[refused..preferred];
        assert!(
            block.contains(
                "rollback_output_configure(state, &output, &snapshot, armed_revert_here);"
            ),
            "a refused mode must restore the state it mutated before answering failed"
        );
        assert!(block.contains("reject(") && block.contains("return;"));

        let rollback = source
            .find("fn rollback_output_configure(")
            .expect("rollback_output_configure in output.rs");
        let rollback_end = source[rollback..]
            .find("\n}\n")
            .map(|at| rollback + at + 3)
            .expect("the end of rollback_output_configure");
        let rollback_body = strip_line_comments(&source[rollback..rollback_end]);
        for marker in [
            "state.set_output_enabled(output, snapshot.enabled)",
            "output.change_current_state(None, Some(snapshot.transform), Some(snapshot.scale), None)",
            "state.output_revert = None;",
            "state.output_revert_timer.cancel();",
            "state.output_settings_touched.remove(&snapshot.name);",
            "state.output_reshaped(output);",
            "state.notify_output_layout();",
            "state.advertise_outputs();",
        ] {
            assert!(
                rollback_body.contains(marker),
                "rollback_output_configure must put back {marker:?}"
            );
        }
    }

    /// A mirror change is a provisional monitor change like any other: the
    /// snapshot has to be taken before `configure_mirror` runs, and the
    /// unconfirmed sink must not overwrite its last confirmed overlay.
    #[test]
    fn an_output_configure_mirror_change_arms_the_revert_and_holds_its_overlay() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let source = crate::headless::add(&mut state).expect("a virtual source");
        let sink = crate::headless::add(&mut state).expect("a virtual sink");
        let sink_output = state.any_output_by_name(&sink).expect("the sink head");
        let mirror = |name: &str, source: Option<&str>| OutputConfigure {
            name: name.to_owned(),
            enabled: None,
            mode: None,
            scale: None,
            transform: None,
            adaptive_sync: None,
            vrr: None,
            mirror: source.map(str::to_owned),
            x: None,
            y: None,
        };

        output_configure(&mut state, mirror(&sink, Some(&source)));
        assert_eq!(state.output_mirrors.get(&sink), Some(&source));
        assert!(
            state.output_revert.is_some(),
            "a mirror change must arm the twelve-second revert"
        );
        assert_eq!(
            state.output_revert_mirrors,
            Some(std::collections::HashMap::new()),
            "the snapshot is the topology from before the attach"
        );
        assert!(
            !state.saved_output_overlays.contains_key(&sink),
            "an unconfirmed mirror change is not saved before confirm"
        );

        // Confirming records the confirmed mirrored overlay for the sink.
        state.confirm_output_revert();
        let confirmed_overlay = state
            .saved_output_overlays
            .get(&sink)
            .cloned()
            .expect("the confirmed sink overlay is recorded");
        assert_eq!(confirmed_overlay.mirror, Some(source.clone()));

        // Detaching while unconfirmed arms another revert, snapshots the
        // mirror topology before the detach, and leaves the last confirmed
        // overlay in place rather than writing the detached state down.
        output_configure(&mut state, mirror(&sink, Some("")));
        assert!(!state.output_mirrors.contains_key(&sink));
        assert!(state.output_revert.is_some());
        assert_eq!(
            state
                .output_revert_mirrors
                .as_ref()
                .and_then(|mirrors| mirrors.get(&sink)),
            Some(&source),
            "the unconfirmed detach snapshots the mirror pair it has to restore"
        );
        assert_eq!(
            state
                .saved_output_overlays
                .get(&sink)
                .and_then(|overlay| overlay.mirror.clone()),
            Some(source.clone()),
            "an unconfirmed detached sink must not overwrite its last confirmed overlay"
        );

        // Letting the countdown run puts the sink back behind its source.
        state.output_revert_tick();
        assert_eq!(state.output_mirrors.get(&sink), Some(&source));
        assert!(state.space.output_geometry(&sink_output).is_none());

        // Confirming the detach instead records the sink's independent state.
        output_configure(&mut state, mirror(&sink, Some("")));
        state.confirm_output_revert();
        assert_eq!(
            state
                .saved_output_overlays
                .get(&sink)
                .and_then(|overlay| overlay.mirror.clone()),
            Some(String::new()),
            "a confirmed detach writes the sink's independent overlay"
        );
    }

    /// A bare `enabled: true` maps an unremembered head to the right of the
    /// current desk, so its rectangle has to be validated there — and a
    /// rectangle that would push the desk past one frame must be refused
    /// before the enable and its revert arm land.
    #[test]
    fn a_bare_enable_validates_the_rectangle_it_will_map() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let first = crate::headless::add(&mut state).expect("a wide virtual head");
        let second = crate::headless::add(&mut state).expect("a virtual head to enable");
        let first_output = state.any_output_by_name(&first).expect("the first head");
        let second_output = state.any_output_by_name(&second).expect("the second head");
        first_output.change_current_state(
            Some(OutputMode {
                size: (16000, 100).into(),
                refresh: 60_000,
            }),
            Some(SmithayTransform::Normal),
            Some(Scale::Integer(1)),
            None,
        );
        state.map_output_at(&first_output, (0, 0));
        state.set_output_enabled(&second_output, false);
        state.output_memory.remove(&second);

        output_configure(
            &mut state,
            OutputConfigure {
                name: second.clone(),
                enabled: Some(true),
                mode: None,
                scale: None,
                transform: None,
                adaptive_sync: None,
                vrr: None,
                mirror: None,
                x: None,
                y: None,
            },
        );

        assert!(
            !state.output_is_enabled(&second_output),
            "enabling at the right edge would span 17920 pixels and must be refused"
        );
        assert!(state.space.output_geometry(&second_output).is_none());
        assert!(
            state.output_revert.is_none(),
            "a refused bare enable must not arm a revert"
        );
    }

    /// An unremembered disabled head is placed to the right of the desk when
    /// enabled, not at `(0, 0)`. Validating the origin rejected a legal enable
    /// once the other head sat far to the right — the projected layout spanned
    /// 21920 pixels even though the real one spans 3840.
    #[test]
    fn an_unremembered_disabled_head_is_validated_where_it_will_be_mapped() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let first = crate::headless::add(&mut state).expect("a virtual head");
        let second = crate::headless::add(&mut state).expect("a disabled virtual head");
        let first_output = state.any_output_by_name(&first).expect("the first head");
        let second_output = state.any_output_by_name(&second).expect("the second head");
        state.map_output_at(&first_output, (20_000, 0));
        state.set_output_enabled(&second_output, false);
        state.output_memory.remove(&second);

        output_configure(
            &mut state,
            OutputConfigure {
                name: second.clone(),
                enabled: None,
                mode: None,
                scale: Some(1.0),
                transform: None,
                adaptive_sync: None,
                vrr: None,
                mirror: None,
                x: None,
                y: None,
            },
        );

        assert!(
            state.output_is_enabled(&second_output),
            "a legal geometry configure must not be refused by validating (0, 0)"
        );
        assert_eq!(
            state
                .space
                .output_geometry(&second_output)
                .map(|geometry| geometry.loc),
            Some((21_920, 0).into()),
            "the enabled head lands at the right edge of the desk"
        );
    }

    /// Detaching a mirror sink maps it beside its source; that rectangle has
    /// to clear the layout extent check before `configure_mirror` runs.
    #[test]
    fn detaching_a_mirror_validates_the_rectangle_it_will_map_back_at() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let source = crate::headless::add(&mut state).expect("a wide virtual source");
        let sink = crate::headless::add(&mut state).expect("a wide virtual sink");
        let source_output = state.any_output_by_name(&source).expect("the source head");
        let sink_output = state.any_output_by_name(&sink).expect("the sink head");
        let wide = OutputMode {
            size: (15000, 100).into(),
            refresh: 60_000,
        };
        source_output.change_current_state(
            Some(wide),
            Some(SmithayTransform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        sink_output.change_current_state(
            Some(wide),
            Some(SmithayTransform::Normal),
            Some(Scale::Integer(1)),
            Some((1920, 0).into()),
        );
        state
            .configure_mirror(&sink_output, Some(&source))
            .expect("matching wide heads mirror");

        output_configure(
            &mut state,
            OutputConfigure {
                name: sink.clone(),
                enabled: None,
                mode: None,
                scale: None,
                transform: None,
                adaptive_sync: None,
                vrr: None,
                mirror: Some(String::new()),
                x: None,
                y: None,
            },
        );

        assert_eq!(
            state.output_mirrors.get(&sink),
            Some(&source),
            "detaching would map a 30000-pixel desk and must be refused"
        );
        assert!(state.space.output_geometry(&sink_output).is_none());
        assert!(state.output_revert.is_none());
    }

    /// A config-file reload skips a request that matches what the head is
    /// already doing. A mode the output cannot resolve matches nothing: if it
    /// were treated as live, the invalid request would be skipped instead of
    /// reaching `output_configure` and being rejected.
    #[test]
    fn an_unresolvable_mode_is_not_treated_as_matching_live() {
        let (_loop, state, output) = state_with_a_head();
        let unresolvable = configure(
            Some(ModeRequest {
                width: 999,
                height: 999,
                refresh: 0,
            }),
            None,
        );
        assert!(
            !output_configure_matches_live(&state, &output, &unresolvable),
            "an unresolvable mode must not be skipped as already live"
        );
        let live = configure(
            Some(ModeRequest {
                width: 1920,
                height: 1080,
                refresh: 60_000,
            }),
            None,
        );
        assert!(
            output_configure_matches_live(&state, &output, &live),
            "the head's own current and preferred mode still matches live"
        );
    }
}
