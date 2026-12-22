// SPDX-License-Identifier: GPL-3.0-or-later
//
// wlr-layer-shell. Ports src/layer_shell.c.
//
// The one shell protocol Viewport genuinely needs from outside, and the reason
// is that it is not a layout protocol. A launcher, a notification daemon, a
// lock screen's backdrop — these are not windows the shell arranges, they are
// surfaces that ask for a layer and a strip of the edge, and the answer is the
// same whatever the layout is. So unlike xdg-shell, this is the compositor's
// to answer, and the shell is not consulted.
//
// What it does have to tell the shell is the usable area: an exclusive zone
// takes space away from where windows may go, and only the shell places
// windows.

use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::desktop::{layer_map_for_output, LayerSurface, PopupKind};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::get_parent;
use smithay::wayland::shell::wlr_layer::{
    Layer, LayerSurface as WlrLayerSurface, WlrLayerShellHandler, WlrLayerShellState,
};

use crate::state::ViewportState;

impl WlrLayerShellHandler for ViewportState {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        // The output the client named, the active one, or the first there is.
        // A client may legitimately not care, and there is always somewhere to
        // put it as long as an output exists at all.
        let output = wl_output
            .as_ref()
            .and_then(Output::from_resource)
            .or_else(|| {
                self.active_output
                    .as_deref()
                    .and_then(|n| self.output_by_name(n))
            })
            .or_else(|| self.space.outputs().next().cloned());
        let Some(output) = output else {
            // Nothing to attach it to. Closing says so rather than leaving the
            // client waiting for a configure that cannot be computed.
            tracing::warn!("layer surface {namespace:?} arrived with no output to put it on");
            surface.send_close();
            return;
        };

        tracing::debug!("layer surface {namespace:?} on {}", output.name());
        let layer = LayerSurface::new(surface, namespace);
        let (policy, _) = crate::layer::apply(&layer, &self.layer_rules);
        log_policy(&layer, policy);
        let mut map = layer_map_for_output(&output);
        if let Err(e) = map.map_layer(&layer) {
            tracing::warn!("could not map a layer surface: {e}");
            return;
        }
        drop(map);
        crate::layer::set_owner(&layer, output.clone());

        // An exclusive zone changes where windows may go, and the shell is
        // what puts them there.
        self.notify_output_layout();
        self.needs_render = true;
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        // A menu hanging off this surface has lost its anchor. The popup tree
        // is hung from the surface that is going away, so this callback is the
        // last moment it can be reached; a client that is never told leaves a
        // menu up that nothing draws, holding a pointer and keyboard grab
        // aimed at a surface that no longer exists.
        self.dismiss_surface_popups_and_focus(surface.wl_surface());
        crate::layer::clear_owner(surface.wl_surface());
        let outputs = self.physical_outputs();
        let found = outputs.iter().find_map(|output| {
            let map = layer_map_for_output(output);
            let layer = map
                .layers()
                .find(|layer| layer.layer_surface() == &surface)
                .cloned();
            layer.map(|layer| (output.clone(), layer))
        });
        let Some((output, layer)) = found else {
            let mut cleaned = false;
            for output in outputs {
                let mut map = layer_map_for_output(&output);
                let before = map.len();
                map.cleanup();
                cleaned |= map.len() != before;
            }
            if cleaned {
                self.notify_output_layout();
                self.needs_render = true;
                let _ = self.refresh_pointer_focus();
            }
            return;
        };
        let was_wallpaper = layer.layer() == Layer::Background;
        let mut map = layer_map_for_output(&output);
        map.unmap_layer(&layer);
        map.arrange();
        drop(map);

        // The wallpaper program has gone — swaybg killed, hyprpaper restarting
        // — so the terminal can have the position back. Checked rather than
        // assumed: a second wallpaper client on another monitor is still one,
        // and this runs after the unmap so what it counts is what is left.
        if was_wallpaper {
            self.background_reclaim_wallpaper(&output);
        }

        // The space it reserved is usable again.
        self.notify_output_layout();
        self.needs_render = true;
        let _ = self.refresh_pointer_focus();
    }

    fn new_popup(
        &mut self,
        parent: WlrLayerSurface,
        surface: smithay::wayland::shell::xdg::PopupSurface,
    ) {
        // A launcher's completion list. Tracked like any other popup; it is
        // positioned against its parent, which is not a window this compositor
        // has a rectangle for.
        //
        // And unconstrained like any other. Without this, a menu anchored to
        // a bar near an output edge stayed wherever the client's positioner
        // put it: the layer map never runs `get_unconstrained_geometry`, so a
        // tray menu hanging off the right edge was clipped by the output
        // instead of sliding into it. The resolver inside reads the layer's
        // geometry from the surface's owner, which `get_popup` recorded.
        self.unconstrain_popup(&surface);
        // The xdg half of this popup — `xdg_surface.get_popup` — arrived
        // first, and the manager already holds it as an unmapped popup; the
        // first commit is what moves it into the tree. Tracking it a second
        // time here put the one popup in the tree twice, so a bar's menu was
        // drawn twice and every geometry walk saw it double.
        if self.popups.find_popup(surface.wl_surface()).is_none() {
            if let Err(error) = self.popups.track_popup(PopupKind::Xdg(surface.clone())) {
                tracing::warn!("could not track a layer popup: {error}");
                return;
            }
        }
        if crate::layer::inherit_owner(surface.wl_surface(), parent.wl_surface()) {
            crate::layer::register_popup(&surface);
        }
    }
}

impl ViewportState {
    /// Re-resolve every mapped layer in place after a config reload.
    pub fn refresh_layer_policies(&mut self) {
        let mut mapped = 0usize;
        let mut changed = 0usize;
        let mut stacking_changed = false;
        // Disabled and mirror outputs are absent from Space but retain their
        // layer maps. Refresh them now so re-enabling one cannot revive stale
        // capture policy.
        for output in self.physical_outputs() {
            let map = layer_map_for_output(&output);
            for layer in map.layers() {
                mapped += 1;
                let previous = crate::layer::policy(layer, &self.layer_rules);
                let (policy, did_change) = crate::layer::apply(layer, &self.layer_rules);
                if did_change {
                    changed += 1;
                    stacking_changed |= previous.z_index != policy.z_index;
                    log_policy(layer, policy);
                }
            }
        }
        tracing::debug!("layer rules: refreshed {mapped} mapped surfaces; {changed} changed");
        self.needs_render = true;
        if stacking_changed {
            let _ = self.refresh_pointer_focus();
        }
    }

    /// Size a layer surface and send its configure, once it has committed.
    ///
    /// Returns whether the committing surface is the root layer surface
    /// *with a buffer attached* — the only surface a TOPLEVEL layer lookup
    /// can find, and the only state in which it may take the keyboard, so
    /// the commit handler can skip the keyboard-interactivity scan for
    /// popups, subsurfaces, and a root that has just unmapped (or not yet
    /// painted): none of those is visible, and handing the keyboard to one
    /// is focus on an invisible surface.
    ///
    /// Called from the commit handler: a layer surface has no size until it
    /// has been arranged, and it will not paint until it has been configured.
    pub fn layer_commit(&mut self, surface: &WlSurface) -> bool {
        let mut owner_surface = surface.clone();
        while let Some(parent) = get_parent(&owner_surface) {
            owner_surface = parent;
        }
        let Some((output, layer)) = crate::layer::owner(&owner_surface) else {
            return false;
        };
        let is_root = layer.wl_surface() == surface;

        let sent = is_root
            && smithay::wayland::compositor::with_states(surface, |states| {
                states
                    .data_map
                    .get::<smithay::wayland::shell::wlr_layer::LayerSurfaceData>()
                    // Read, not obeyed: a panic in whichever thread held this
                    // last says nothing about the configure, and a poisoned
                    // lock here would leave a layer surface unpainted. The
                    // same pattern `render_frame` uses for the same kind of
                    // lock.
                    .map(|data| {
                        data.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .initial_configure_sent
                    })
                    .unwrap_or(true)
            });

        let has_buffer =
            with_renderer_surface_state(layer.wl_surface(), |state| state.buffer().is_some())
                .unwrap_or(false);
        let drawable_changed = crate::layer::set_drawable(&layer, has_buffer, &self.layer_rules);
        let just_unmapped = is_root && drawable_changed && !has_buffer;

        let mut map = layer_map_for_output(&output);
        // Arrange first, so the size the client asked for is respected before
        // it is told what it got.
        let changed = is_root && map.arrange();
        // Arranging does not send the first configure, and a layer surface
        // will not paint before it has one. wmenu asks for width 0 — meaning
        // "the compositor decides" — so without this it allocates a
        // zero-width buffer and the connection dies on an invalid shm pool.
        // Skip the null-buffer unmap commit itself: Smithay's pre-commit hook
        // just reset `initial_configure_sent = false` for the client's next
        // unbuffered initial commit to re-map.
        if is_root && !sent && !just_unmapped {
            layer.layer_surface().send_configure();
        }
        let protocol_layer_changed = crate::layer::update_protocol_layer(&layer, &self.layer_rules);
        let surface_hit_state_changed =
            crate::layer::hit_test_state_changed(surface, crate::layer::popup_geometry(surface));
        let pointer_stack_changed =
            drawable_changed || protocol_layer_changed || surface_hit_state_changed;
        drop(map);

        if just_unmapped {
            self.dismiss_surface_popups_and_focus(layer.wl_surface());
            if layer.layer() == Layer::Background && !self.wallpaper_layer_on(&output) {
                self.background_reclaim_wallpaper(&output);
            }
        }

        // A wallpaper program — swaybg, hyprpaper — asks for the background
        // layer, which is drawn over the terminal this compositor can draw as
        // the wallpaper. Two things claiming the same position is one of them
        // painting for nothing, so the terminal stands down.
        //
        // Here rather than where the layer surface was created, because a
        // surface exists before it has painted and may never paint at all: a
        // wallpaper client that died between asking for the layer and drawing
        // on it took the terminal with it and left the desktop blank for the
        // rest of the session, since the position is only offered back when a
        // layer is destroyed. `wallpaper_layer_on` is what counts a mapped one.
        if is_root && self.wallpaper_layer_on(&output) {
            self.background_yield_to_wallpaper(&output);
        }

        if changed {
            self.notify_output_layout();
        }
        self.needs_render = true;
        if changed || pointer_stack_changed {
            let _ = self.refresh_pointer_focus();
        }
        // Not merely `is_root`: a root whose buffer just went away has
        // just had its focus cleared above, and answering true here sent
        // the caller straight back into `focus_layer_if_exclusive` to
        // hand the keyboard to the invisible surface again.
        is_root && has_buffer
    }

    /// Give a layer surface the keyboard if it asked for it.
    ///
    /// A launcher is unusable without this: it asks for exclusive
    /// interactivity precisely so that typing reaches it rather than whatever
    /// was focused before. `OnDemand` is left to the click that focuses it,
    /// and `None` never takes focus at all.
    pub fn focus_layer_if_exclusive(&mut self, surface: &WlSurface) {
        use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;

        // A launcher's exclusive grab is not a way through a lock screen.
        // While locked the lock surface is the one thing allowed to take the
        // keyboard; a layer that commits behind it stays unfocused until the
        // session unlocks.
        if self.locked {
            return;
        }

        // An unbuffered surface is not on screen yet: the initial commit
        // that earns a layer its configure, and the commit that unmaps it,
        // both ask for exclusive interactivity while nothing is drawn.
        // The keyboard belongs to a surface that is actually painted.
        let has_buffer =
            with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false);
        if !has_buffer {
            return;
        }

        let wants = self.space.outputs().any(|output| {
            layer_map_for_output(output)
                .layer_for_surface(surface, smithay::desktop::WindowSurfaceType::TOPLEVEL)
                .map(|layer| {
                    layer.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
                })
                .unwrap_or(false)
        });
        if !wants {
            return;
        }

        if let Some(keyboard) = self.seat.get_keyboard() {
            // Already there, and nothing to do: re-setting the focus re-sends
            // the enter and re-announces it, and with two exclusive layers
            // committing on the same frame the last one would win for no
            // reason — the surface that has the keyboard keeps it.
            let already = keyboard
                .current_focus()
                .map(|focus| focus.is_surface(surface))
                .unwrap_or(false);
            if already {
                return;
            }
            // Nor from another exclusive layer surface: two launchers
            // committing in turn would otherwise ping-pong the keyboard
            // on every commit either of them made, each repaint taking
            // the keys from the other for no user's reason. Whoever
            // holds it keeps it until a press or an unmap moves it; an
            // ordinary window, by contrast, is exactly what an exclusive
            // layer exists to take the keyboard from.
            let other_exclusive_holds = keyboard.current_focus().is_some_and(|focus| {
                !focus.is_surface(surface) && {
                    let holder = focus.surface().clone();
                    let mut root = holder.clone();
                    let mut owner = crate::layer::owner(&root);
                    while owner.is_none() {
                        match get_parent(&root) {
                            Some(parent) => {
                                root = parent;
                                owner = crate::layer::owner(&root);
                            }
                            None => break,
                        }
                    }
                    owner.is_some_and(|(_, layer)| {
                        layer.wl_surface() != surface
                            && layer.cached_state().keyboard_interactivity
                                == KeyboardInteractivity::Exclusive
                    })
                }
            });
            if other_exclusive_holds {
                return;
            }
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            // A client grab (XGrabKeyboard or a popup menu) would swallow the
            // launcher's focus and leave the keys on the old window; release
            // it first.
            self.set_keyboard_focus(Some(surface.clone().into()), serial);
        }
        // The shell draws focus rings from this, and a layer surface is not
        // one of its views — so it has to hear that no view holds focus now.
        self.notify_focus(crate::views::NO_VIEW);
        // A launcher that takes the keyboard is the desk being used, and a
        // window's pointer capture belongs to the window that had it. Left
        // alone, the capture keeps the cursor hidden and every click aimed
        // at a window behind the launcher.
        self.release_any_capture();
    }

    /// The part of an output windows may use, after exclusive zones.
    ///
    /// A bar that reserved the top of the screen has taken that space away
    /// from the shell, which is the only thing that places windows — so this
    /// is what `output.layout` has to carry rather than the whole rectangle.
    pub fn usable_area(
        &self,
        output: &Output,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
        let geometry = self.space.output_geometry(output).unwrap_or_default();
        let mut usable = layer_map_for_output(output).non_exclusive_zone();
        // The map works in output-local coordinates; the shell works in the
        // layout's.
        usable.loc += geometry.loc;
        usable
    }
}

fn log_policy(layer: &LayerSurface, policy: crate::layer::Policy) {
    tracing::debug!(
        "layer surface {:?}: policy opacity={} capture={} blur={} z_index={}",
        layer.namespace(),
        policy.opacity,
        policy.capture,
        policy.blur,
        policy.z_index
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::test_client::{make_shm_buffer, Harness};
    use smithay::output::Scale;
    use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface as ServerSurface;
    use smithay::utils::{Logical, Rectangle};
    use wayland_client::protocol::wl_surface;
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer as ClientLayer;
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_surface_v1, zwlr_layer_surface_v1::Anchor,
    };

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// Map one layer surface and answer where the compositor put it.
    ///
    /// The buffer is sized to the configure the compositor sent, so the
    /// rectangle read back is the one a real client would be drawn into rather
    /// than the size it asked for.
    fn map_panel(
        h: &mut Harness,
        namespace: &str,
        anchor: Anchor,
        size: (u32, u32),
        exclusive: i32,
    ) -> (
        zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        wl_surface::WlSurface,
    ) {
        let qh = h.queue.handle();
        let compositor = h.client.compositor.clone().expect("compositor");
        let layer_shell = h.client.layer_shell.clone().expect("layer shell");
        let shm = h.client.shm.clone().expect("shm");

        let surface = compositor.create_surface(&qh, ());
        let layer = layer_shell.get_layer_surface(
            &surface,
            None,
            ClientLayer::Top,
            namespace.to_owned(),
            &qh,
            (),
        );
        layer.set_anchor(anchor);
        layer.set_exclusive_zone(exclusive);
        layer.set_size(size.0, size.1);
        surface.commit();
        h.pump();

        let serial = h
            .client
            .layer_configure_serials
            .pop()
            .expect("initial layer configure");
        let (configured_width, configured_height) =
            h.client.layer_sizes.pop().expect("configured layer size");
        layer.ack_configure(serial);
        let buffer = make_shm_buffer(
            &shm,
            &qh,
            configured_width as i32,
            configured_height as i32,
            namespace,
        );
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        h.pump();
        (layer, surface)
    }

    fn panel_geometry(h: &Harness, namespace: &str) -> Rectangle<i32, Logical> {
        let map = layer_map_for_output(&h._output);
        let layer = map
            .layers()
            .find(|layer| layer.namespace() == namespace)
            .unwrap_or_else(|| panic!("{namespace} is not mapped"));
        map.layer_geometry(layer)
            .unwrap_or_else(|| panic!("{namespace} has no geometry"))
    }

    fn server_surface(h: &Harness, namespace: &str) -> ServerSurface {
        let map = layer_map_for_output(&h._output);
        let surface = map
            .layers()
            .find(|layer| layer.namespace() == namespace)
            .unwrap_or_else(|| panic!("{namespace} is not mapped"))
            .wl_surface()
            .clone();
        surface
    }

    /// An open menu hanging off a layer surface: the client half of it.
    /// Returns the popup's surface and its xdg_surface (a submenu is opened
    /// against the latter).
    fn open_popup(
        h: &mut Harness,
        bar: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    ) -> (
        wl_surface::WlSurface,
        wayland_protocols::xdg::shell::client::xdg_surface::XdgSurface,
    ) {
        let qh = h.queue.handle();
        let compositor = h.client.compositor.clone().expect("compositor");
        let wm_base = h.client.wm_base.clone().expect("wm_base");
        let shm = h.client.shm.clone().expect("shm");

        let positioner = wm_base.create_positioner(&qh, ());
        positioner.set_size(100, 50);
        positioner.set_anchor_rect(0, 0, 10, 10);
        positioner
            .set_anchor(wayland_protocols::xdg::shell::client::xdg_positioner::Anchor::BottomLeft);
        positioner.set_gravity(
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::BottomRight,
        );

        let popup_surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&popup_surface, &qh, ());
        // The xdg half first, with no parent: a layer surface is not an
        // xdg_surface, and the parent is recorded by the layer request below.
        let popup = xdg_surface.get_popup(None, &positioner, &qh, ());
        bar.get_popup(&popup);
        popup_surface.commit();
        h.pump();

        let serial = h.client.configure_serials.pop().expect("popup configure");
        xdg_surface.ack_configure(serial);
        let buffer = make_shm_buffer(&shm, &qh, 100, 50, "popup");
        popup_surface.attach(Some(&buffer), 0, 0);
        popup_surface.commit();
        h.pump();
        (popup_surface, xdg_surface)
    }

    /// A submenu opened against `parent`'s xdg_surface — the nested case,
    /// which arrives only through the xdg hook, never the layer one.
    fn open_submenu(
        h: &mut Harness,
        parent: &wayland_protocols::xdg::shell::client::xdg_surface::XdgSurface,
    ) -> wl_surface::WlSurface {
        let qh = h.queue.handle();
        let compositor = h.client.compositor.clone().expect("compositor");
        let wm_base = h.client.wm_base.clone().expect("wm_base");
        let shm = h.client.shm.clone().expect("shm");

        let positioner = wm_base.create_positioner(&qh, ());
        positioner.set_size(80, 40);
        positioner.set_anchor_rect(0, 0, 10, 10);
        positioner.set_anchor(wayland_protocols::xdg::shell::client::xdg_positioner::Anchor::Right);
        positioner
            .set_gravity(wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::Right);

        let popup_surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&popup_surface, &qh, ());
        let _popup = xdg_surface.get_popup(Some(parent), &positioner, &qh, ());
        popup_surface.commit();
        h.pump();

        let serial = h.client.configure_serials.pop().expect("submenu configure");
        xdg_surface.ack_configure(serial);
        let buffer = make_shm_buffer(&shm, &qh, 80, 40, "submenu");
        popup_surface.attach(Some(&buffer), 0, 0);
        popup_surface.commit();
        h.pump();
        popup_surface
    }

    #[test]
    fn exclusive_zone_reserves_its_edge_and_is_released_on_destroy() {
        let mut h = Harness::new("zone-edge");
        assert_eq!(h.state.usable_area(&h._output), rect(0, 0, 1920, 1080));

        let (layer, surface) = map_panel(
            &mut h,
            "bar",
            Anchor::Top | Anchor::Left | Anchor::Right,
            (0, 30),
            30,
        );
        assert_eq!(panel_geometry(&h, "bar"), rect(0, 0, 1920, 30));
        assert_eq!(
            h.state.usable_area(&h._output),
            rect(0, 30, 1920, 1050),
            "a top bar's exclusive zone has to come off the top of the output"
        );

        // The role object first: that is what the compositor is told about,
        // and it is where the popup tree and the reserved strip are hung from.
        layer.destroy();
        surface.destroy();
        h.pump();

        assert_eq!(
            h.state.usable_area(&h._output),
            rect(0, 0, 1920, 1080),
            "the space a bar reserved is usable again once it is gone"
        );
    }

    #[test]
    fn two_panels_on_one_edge_reserve_additively() {
        let mut h = Harness::new("zone-additive");
        map_panel(
            &mut h,
            "bar-a",
            Anchor::Top | Anchor::Left | Anchor::Right,
            (0, 30),
            30,
        );
        assert_eq!(h.state.usable_area(&h._output), rect(0, 30, 1920, 1050));

        map_panel(
            &mut h,
            "bar-b",
            Anchor::Top | Anchor::Left | Anchor::Right,
            (0, 24),
            24,
        );

        assert_eq!(
            panel_geometry(&h, "bar-b"),
            rect(0, 30, 1920, 24),
            "the second bar is placed below the first, not on top of it"
        );
        assert_eq!(
            h.state.usable_area(&h._output),
            rect(0, 54, 1920, 1026),
            "both strips are reserved: the zones add up rather than replace"
        );
    }

    #[test]
    fn anchors_place_a_panel_on_a_scaled_output() {
        let mut h = Harness::new("scaled");
        // 1920x1080 at scale 2 is 960x540 logical, and layer surfaces are
        // arranged in logical coordinates.
        h._output
            .change_current_state(None, None, Some(Scale::Fractional(2.0)), None);
        assert_eq!(h.state.usable_area(&h._output), rect(0, 0, 960, 540));

        map_panel(
            &mut h,
            "top-bar",
            Anchor::Top | Anchor::Left | Anchor::Right,
            (0, 30),
            30,
        );
        assert_eq!(
            panel_geometry(&h, "top-bar"),
            rect(0, 0, 960, 30),
            "stretched across the logical width, not the physical one"
        );

        // Anchored to two edges with margins on both: the surface sits inside
        // them rather than under them.
        let qh = h.queue.handle();
        let compositor = h.client.compositor.clone().expect("compositor");
        let layer_shell = h.client.layer_shell.clone().expect("layer shell");
        let surface = compositor.create_surface(&qh, ());
        let corner = layer_shell.get_layer_surface(
            &surface,
            None,
            ClientLayer::Top,
            "corner".to_owned(),
            &qh,
            (),
        );
        corner.set_anchor(Anchor::Bottom | Anchor::Right);
        corner.set_margin(0, 10, 5, 0);
        corner.set_size(200, 100);
        surface.commit();
        h.pump();
        let serial = h.client.layer_configure_serials.pop().expect("configure");
        corner.ack_configure(serial);
        let shm = h.client.shm.clone().expect("shm");
        let buffer = make_shm_buffer(&shm, &qh, 200, 100, "corner");
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        h.pump();

        assert_eq!(
            panel_geometry(&h, "corner"),
            rect(960 - 10 - 200, 540 - 5 - 100, 200, 100),
            "bottom-right anchor with margins, in the scaled output's space"
        );
    }

    #[test]
    fn a_layer_popup_is_tracked_once() {
        let mut h = Harness::new("popup-once");
        let (bar, _surface) = map_panel(
            &mut h,
            "bar",
            Anchor::Top | Anchor::Left | Anchor::Right,
            (0, 30),
            30,
        );
        let bar_server = server_surface(&h, "bar");
        let (popup_surface, _popup_xdg) = open_popup(&mut h, &bar);

        // Both `xdg_surface.get_popup` and `zwlr_layer_surface.get_popup` see
        // the one popup. Registering it on each put it in the menu tree twice,
        // so it was drawn twice and every damage and geometry walk saw double.
        assert_eq!(
            smithay::desktop::PopupManager::popups_for_surface(&bar_server).count(),
            1,
            "one layer popup is one entry in the menu tree"
        );

        popup_surface.destroy();
        h.pump();
        assert_eq!(
            smithay::desktop::PopupManager::popups_for_surface(&bar_server).count(),
            0
        );
    }

    #[test]
    fn a_submenu_of_a_layer_popup_inherits_the_layer_owner() {
        let mut h = Harness::new("popup-nested");
        let (bar, _surface) = map_panel(
            &mut h,
            "bar",
            Anchor::Top | Anchor::Left | Anchor::Right,
            (0, 30),
            30,
        );
        let bar_server = server_surface(&h, "bar");
        let (_popup_surface, popup_xdg) = open_popup(&mut h, &bar);

        // The submenu never sees `zwlr_layer_surface.get_popup` — only the
        // xdg hook knows it exists. It still has to be registered against
        // the layer, or its commits are not layer commits, its geometry
        // never enters the hit test, and its output (hence its fractional
        // scale) resolves to the first output there is.
        let _submenu_surface = open_submenu(&mut h, &popup_xdg);
        let bar_popups: Vec<_> = smithay::desktop::PopupManager::popups_for_surface(&bar_server)
            .map(|(popup, _)| popup.wl_surface().clone())
            .collect();
        assert_eq!(
            bar_popups.len(),
            2,
            "the menu and its submenu are both tracked"
        );
        let popup_server = bar_popups[0].clone();
        let submenu_server = bar_popups
            .iter()
            .find(|surface| **surface != popup_server)
            .expect("the nested popup")
            .clone();

        let owner = crate::layer::owner(&submenu_server)
            .expect("a submenu of a layer popup has its layer's owner");
        assert_eq!(owner.0.name(), h._output.name());
        assert_eq!(owner.1.wl_surface(), &bar_server);
        assert!(
            crate::layer::popup_geometry(&submenu_server).is_some(),
            "the nested popup is registered, so its geometry is readable"
        );

        // And the fractional-scale lookup the owner exists for: the nested
        // popup, its parent popup and the layer itself all resolve to the
        // output the layer mapped on — not to the fallback.
        for surface in [&bar_server, &popup_server, &submenu_server] {
            assert_eq!(
                h.state
                    .output_for_surface(surface)
                    .map(|output| output.name()),
                Some(h._output.name().to_owned()),
                "every surface in the layer popup chain resolves to its output"
            );
        }
    }

    #[test]
    fn a_popup_whose_parent_is_destroyed_is_dismissed() {
        let mut h = Harness::new("popup-orphan");
        let (bar, bar_surface) = map_panel(
            &mut h,
            "bar",
            Anchor::Top | Anchor::Left | Anchor::Right,
            (0, 30),
            30,
        );
        let bar_server = server_surface(&h, "bar");
        let (popup_surface, _popup_xdg) = open_popup(&mut h, &bar);
        assert!(!h.client.popup_done);

        // The bar goes away under its own menu. The client has to be told:
        // nothing draws a popup anchored to a surface that no longer exists,
        // and a client that is not told never destroys it, so the grab it took
        // stays aimed at nothing.
        bar.destroy();
        bar_surface.destroy();
        h.pump();
        assert!(
            h.client.popup_done,
            "the compositor must dismiss a popup whose layer parent is gone"
        );
        assert_eq!(
            smithay::desktop::PopupManager::popups_for_surface(&bar_server).count(),
            0,
            "the dismissed popup must not still be reachable through the dead parent"
        );

        // A popup that has not yet acted on the dismissal still commits; that
        // must be uneventful rather than a read of the parent that has gone.
        let qh = h.queue.handle();
        let shm = h.client.shm.clone().expect("shm");
        let buffer = make_shm_buffer(&shm, &qh, 100, 50, "orphan");
        popup_surface.attach(Some(&buffer), 0, 0);
        popup_surface.commit();
        assert!(
            h.try_pump().is_ok(),
            "committing an orphaned popup must not fault on its dead parent"
        );

        popup_surface.destroy();
        assert!(h.try_pump().is_ok());
    }

    fn keyboard_focus_surface(h: &Harness) -> Option<ServerSurface> {
        h.state
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .map(|focus| focus.surface().clone())
    }

    /// Create an exclusive layer surface and make its initial (unbuffered)
    /// commit, which is what earns it a configure.
    fn create_exclusive_layer(
        h: &mut Harness,
        namespace: &str,
    ) -> (
        zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        wl_surface::WlSurface,
    ) {
        let qh = h.queue.handle();
        let compositor = h.client.compositor.clone().expect("compositor");
        let layer_shell = h.client.layer_shell.clone().expect("layer shell");

        let surface = compositor.create_surface(&qh, ());
        let layer = layer_shell.get_layer_surface(
            &surface,
            None,
            ClientLayer::Top,
            namespace.to_owned(),
            &qh,
            (),
        );
        layer.set_anchor(Anchor::Top | Anchor::Left);
        layer.set_exclusive_zone(0);
        layer.set_size(200, 100);
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        surface.commit();
        h.pump();
        (layer, surface)
    }

    /// Answer the pending configure and paint: the first commit at which the
    /// surface is actually on screen.
    fn paint_exclusive_layer(
        h: &mut Harness,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        surface: &wl_surface::WlSurface,
        namespace: &str,
    ) {
        let qh = h.queue.handle();
        let shm = h.client.shm.clone().expect("shm");
        let serial = h
            .client
            .layer_configure_serials
            .pop()
            .expect("initial layer configure");
        let (configured_width, configured_height) =
            h.client.layer_sizes.pop().expect("configured layer size");
        layer.ack_configure(serial);
        let buffer = make_shm_buffer(
            &shm,
            &qh,
            configured_width as i32,
            configured_height as i32,
            namespace,
        );
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        h.pump();
    }

    #[test]
    fn an_unbuffered_exclusive_layer_does_not_take_the_keyboard() {
        let mut h = Harness::new("exclusive-unbuffered");
        let webview_id = h.create_and_map(200, 200, "exclusive-unbuffered-window").0;
        h.state
            .handle_request(viewport_ipc::Request::ViewFocus { id: webview_id });
        let webview = h.state.views.get(webview_id).unwrap().surface().unwrap();
        assert_eq!(
            keyboard_focus_surface(&h).as_ref(),
            Some(&webview),
            "the window holds the keyboard to start with"
        );

        // The initial commit asks for exclusive interactivity before a
        // buffer exists. Nothing is drawn yet, so the keyboard stays put;
        // it moves only once the surface has actually painted.
        let (layer, surface) = create_exclusive_layer(&mut h, "exclusive-unbuffered-layer");
        assert_eq!(
            keyboard_focus_surface(&h).as_ref(),
            Some(&webview),
            "an unbuffered exclusive layer must not steal focus from the window"
        );

        paint_exclusive_layer(&mut h, &layer, &surface, "exclusive-unbuffered-layer");
        assert_eq!(
            keyboard_focus_surface(&h).as_ref(),
            Some(&server_surface(&h, "exclusive-unbuffered-layer")),
            "once painted, the exclusive layer takes the keyboard"
        );
    }

    #[test]
    fn two_exclusive_layers_do_not_ping_pong_the_keyboard() {
        let mut h = Harness::new("exclusive-pingpong");

        let (layer_a, surface_a) = create_exclusive_layer(&mut h, "launcher-a");
        paint_exclusive_layer(&mut h, &layer_a, &surface_a, "launcher-a");
        let a = server_surface(&h, "launcher-a");
        assert_eq!(keyboard_focus_surface(&h).as_ref(), Some(&a));

        // A second exclusive layer painting must not take the keyboard from
        // the first, nor hand it back on its next repaint: whoever holds it
        // keeps it until a press or an unmap moves it.
        let (layer_b, surface_b) = create_exclusive_layer(&mut h, "launcher-b");
        assert_eq!(
            keyboard_focus_surface(&h).as_ref(),
            Some(&a),
            "the second launcher's unbuffered commit leaves focus alone"
        );
        paint_exclusive_layer(&mut h, &layer_b, &surface_b, "launcher-b");
        assert_eq!(
            keyboard_focus_surface(&h).as_ref(),
            Some(&a),
            "the second launcher's first paint does not steal the keyboard"
        );
        surface_a.commit();
        h.pump();
        assert_eq!(
            keyboard_focus_surface(&h).as_ref(),
            Some(&a),
            "and a repaint by the holder does not hand it over either"
        );

        // When the holder unmaps, focus is released rather than passed to
        // the other launcher behind its back; the other launcher takes it
        // on its own next commit, while it is still painted.
        surface_a.attach(None, 0, 0);
        surface_a.commit();
        h.pump();
        assert_eq!(
            keyboard_focus_surface(&h),
            None,
            "unmapping the holder releases the keyboard"
        );
        surface_b.commit();
        h.pump();
        assert_eq!(
            keyboard_focus_surface(&h).as_ref(),
            Some(&server_surface(&h, "launcher-b")),
            "with the keyboard free, the painted launcher takes it on commit"
        );
    }
}
