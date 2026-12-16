// SPDX-License-Identifier: GPL-3.0-or-later

use std::time::Duration;

use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::utils::Point;
use smithay::wayland::compositor::{add_blocker, with_states, Barrier};
use wayland_protocols::wp::color_representation::v1::client::wp_color_representation_surface_v1;
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_pointer_constraints_v1;
use wayland_protocols::wp::tearing_control::v1::client::wp_tearing_control_v1;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1;
use wayland_protocols::xdg::shell::client::{xdg_positioner, xdg_toplevel};

use super::test_client::{make_shm_buffer, Harness};

#[test]
fn configure_batch_coalesces_storm_and_skips_noop_bounce() {
    let mut h = Harness::new("storm");
    let (id, _surface, _xdg_surface, _toplevel, _buffer) = h.create_and_map(100, 80, "storm");
    h.layout(id, 200, 150, false);
    h.pump();
    h.client.configure_serials.clear();
    h.client.toplevel_sizes.clear();

    // A burst of layouts + focus inside one batch coalesces into a single
    // wire configure carrying the net size, Tiled* flags, and Activated.
    h.state.begin_configure_batch();
    h.layout(id, 300, 200, false);
    h.layout(id, 400, 250, false);
    h.layout(id, 500, 300, false);
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id });
    assert!(
        h.client.configure_serials.is_empty(),
        "batching must defer configure emission until batch end"
    );
    h.state.end_configure_batch();
    h.pump();

    assert_eq!(h.client.configure_serials.len(), 1);
    assert_eq!(h.client.toplevel_sizes, vec![(500, 300)]);
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Activated));
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::TiledLeft));

    // A storm that bounces away and back to the current server state emits
    // zero configures once flushed.
    h.client.configure_serials.clear();
    h.client.toplevel_sizes.clear();
    h.state.begin_configure_batch();
    h.layout(id, 640, 480, false);
    h.layout(id, 500, 300, false);
    h.state.end_configure_batch();
    h.pump();
    assert!(
        h.client.configure_serials.is_empty(),
        "no-op bounce inside batch must emit zero configures"
    );

    // Repeating an unchanged decoration refresh emits zero configures.
    h.state.refresh_decoration(id);
    h.pump();
    assert!(
        h.client.configure_serials.is_empty(),
        "unchanged refresh_decoration must emit zero configures"
    );
}

#[test]
fn fullscreen_unfullscreen_resyncs_layout_configure_back_to_tiled_size() {
    let mut h = Harness::new("fs-sync");
    let (id, _surface, _xdg_surface, _toplevel, _buffer) = h.create_and_map(120, 90, "fs-sync");
    h.layout(id, 400, 300, false);
    h.pump();
    h.client.configure_serials.clear();
    h.client.toplevel_sizes.clear();

    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: true,
        });
    h.pump();
    assert_eq!(h.client.toplevel_sizes.last().copied(), Some((1920, 1080)));
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Fullscreen));

    h.client.toplevel_sizes.clear();
    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: false,
        });
    h.pump();
    assert!(!h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Fullscreen));

    // Restoring the exact pre-fullscreen layout size (400x300) must still emit
    // a configure resizing the client back down from 1920x1080.
    h.client.toplevel_sizes.clear();
    h.layout(id, 400, 300, false);
    h.pump();
    assert_eq!(h.client.toplevel_sizes, vec![(400, 300)]);
}

/// Auto-HDR reads the fullscreen state the client has acknowledged, so the two
/// answers must differ while a request is outstanding: `wants_fullscreen` is
/// true from the moment the compositor decides, `is_fullscreen` only once the
/// client commits the ack. Reading the pending one named a screen the window
/// had not been laid out on yet — the one it was about to leave.
#[test]
fn pending_fullscreen_is_not_the_acknowledged_state_auto_hdr_reads() {
    let mut h = Harness::new("fs-ack");
    let (id, surface, xdg_surface, _toplevel, _buffer) = h.create_and_map(120, 90, "fs-ack");
    h.layout(id, 400, 300, false);
    h.pump();

    let view = h.state.views.get(id).expect("view");
    assert!(!view.wants_fullscreen());
    assert!(!view.is_fullscreen());

    h.client.configure_serials.clear();
    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: true,
        });
    h.pump();

    // Decided and configured, but nothing acknowledged yet: the compositor's
    // answer is fullscreen, the state being drawn is not, and the rectangle is
    // still the tiled one. This is the pair of facts the old loop mixed up.
    let view = h.state.views.get(id).expect("view");
    assert!(
        view.wants_fullscreen(),
        "the compositor has decided on fullscreen"
    );
    assert!(
        !view.is_fullscreen(),
        "the client has acknowledged nothing: the window is not drawing fullscreen"
    );

    // The ack arrives with a commit, and the mark it leaves is what tells the
    // loop there is something new to look at.
    let serial = h
        .client
        .configure_serials
        .pop()
        .expect("fullscreen configure");
    h.state.auto_hdr_pending = false;
    xdg_surface.ack_configure(serial);
    surface.commit();
    h.pump();

    let view = h.state.views.get(id).expect("view");
    assert!(
        view.is_fullscreen(),
        "the acknowledged state is fullscreen after the ack commit"
    );
    assert!(
        h.state.auto_hdr_pending,
        "the ack must mark an auto-HDR turn: nothing else on a commit notices it"
    );
}

#[test]
fn xdg_ack_configure_intermediate_and_invalid_serials() {
    let mut h = Harness::new("xdg-ack");
    let (id, surface, xdg_surface, _toplevel, buffer) = h.create_and_map(100, 80, "xdg-ack");
    h.client.configure_serials.clear();

    h.layout(id, 200, 150, false);
    h.pump();
    h.layout(id, 300, 200, false);
    h.pump();
    h.layout(id, 400, 250, false);
    h.pump();

    assert_eq!(h.client.configure_serials.len(), 3);
    let s1 = h.client.configure_serials[0];
    let s2 = h.client.configure_serials[1];

    // Before ack_configure + commit, committed toplevel state must remain un-updated.
    let committed_before = h
        .state
        .views
        .get(id)
        .unwrap()
        .window
        .toplevel()
        .unwrap()
        .with_committed_state(|state| state.and_then(|s| s.size));
    assert_ne!(committed_before, Some((200, 150).into()));
    assert_ne!(committed_before, Some((300, 200).into()));
    assert_ne!(committed_before, Some((400, 250).into()));

    // Acking intermediate S2 applies S2 on commit without prematurely applying S3.
    xdg_surface.ack_configure(s2);
    surface.commit();
    h.pump();
    let committed_after_s2 = h
        .state
        .views
        .get(id)
        .unwrap()
        .window
        .toplevel()
        .unwrap()
        .with_committed_state(|state| state.and_then(|s| s.size));
    assert_eq!(committed_after_s2, Some((300, 200).into()));

    // Acking already-superseded serial S1 must trigger an xdg_wm_base protocol error.
    xdg_surface.ack_configure(s1);
    assert!(
        h.try_pump().is_err(),
        "regressing xdg ack_configure serial must fail with protocol error"
    );
    drop((buffer, xdg_surface, surface));

    // A bogus never-issued serial on a fresh surface must also trigger a protocol error.
    let mut h2 = Harness::new("xdg-bogus");
    let qh = h2.queue.handle();
    let compositor = h2.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h2.client.wm_base.as_ref().expect("wm_base").clone();
    let s = compositor.create_surface(&qh, ());
    let x = wm_base.get_xdg_surface(&s, &qh, ());
    let _t = x.get_toplevel(&qh, ());
    s.commit();
    h2.pump();
    x.ack_configure(999_999);
    assert!(
        h2.try_pump().is_err(),
        "bogus xdg ack_configure serial must fail with protocol error"
    );
}

#[test]
fn layer_ack_configure_intermediate_and_invalid_serials() {
    let mut h = Harness::new("layer-ack");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let layer_shell = h.client.layer_shell.as_ref().expect("layer_shell").clone();
    let shm = h.client.shm.as_ref().expect("shm").clone();

    let surface = compositor.create_surface(&qh, ());
    let layer = layer_shell.get_layer_surface(
        &surface,
        None,
        wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer::Top,
        "cfg-layer".to_owned(),
        &qh,
        (),
    );
    layer.set_size(200, 100);
    surface.commit();
    h.pump();

    let s1 = h
        .client
        .layer_configure_serials
        .pop()
        .expect("initial layer configure");
    layer.ack_configure(s1);
    let buf1 = make_shm_buffer(&shm, &qh, 200, 100, "layer1");
    surface.attach(Some(&buf1), 0, 0);
    surface.commit();
    h.pump();

    // Trigger S2 (240x100) then S3 (300x100).
    h.client.layer_configure_serials.clear();
    layer.set_size(240, 100);
    surface.commit();
    h.pump();
    layer.set_size(300, 100);
    surface.commit();
    h.pump();
    assert_eq!(h.client.layer_configure_serials.len(), 2);
    let s2 = h.client.layer_configure_serials[0];

    // Acking S2 and committing commits 240x100, NOT S3 (300x100).
    layer.ack_configure(s2);
    let buf2 = make_shm_buffer(&shm, &qh, 240, 100, "layer2");
    surface.attach(Some(&buf2), 0, 0);
    surface.commit();
    h.pump();

    let committed_size = {
        let map = smithay::desktop::layer_map_for_output(&h._output);
        let size = map
            .layers()
            .find(|l| l.namespace() == "cfg-layer")
            .expect("layer surface")
            .layer_surface()
            .with_committed_state(|state| state.and_then(|s| s.size));
        size
    };
    assert_eq!(committed_size, Some((240, 100).into()));

    // Already-superseded S1 must fail with invalid_surface_state.
    layer.ack_configure(s1);
    assert!(
        h.try_pump().is_err(),
        "regressing layer ack_configure serial must fail with protocol error"
    );
    drop((buf1, buf2, layer, surface));

    // Bogus never-issued serial on a fresh layer surface must also fail.
    let mut h2 = Harness::new("layer-bogus");
    let qh2 = h2.queue.handle();
    let compositor2 = h2.client.compositor.as_ref().expect("compositor").clone();
    let layer_shell2 = h2.client.layer_shell.as_ref().expect("layer_shell").clone();
    let s = compositor2.create_surface(&qh2, ());
    let l = layer_shell2.get_layer_surface(
        &s,
        None,
        wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer::Top,
        "cfg-layer-bogus".to_owned(),
        &qh2,
        (),
    );
    l.set_size(100, 50);
    s.commit();
    h2.pump();
    l.ack_configure(999_999);
    assert!(
        h2.try_pump().is_err(),
        "bogus layer ack_configure serial must fail with protocol error"
    );
}

#[test]
fn pending_double_buffered_state_does_not_leak_before_commit() {
    let mut h = Harness::new("double-buf");
    let (id, surface, xdg_surface, toplevel, _buffer) = h.create_and_map(160, 120, "double-buf");
    let qh = h.queue.handle();

    let viewporter = h.client.viewporter.as_ref().expect("viewporter").clone();
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    let tearing_mgr = h
        .client
        .tearing_manager
        .as_ref()
        .expect("tearing manager")
        .clone();
    let tearing = tearing_mgr.get_tearing_control(&surface, &qh, ());
    let icon_mgr = h
        .client
        .icon_manager
        .as_ref()
        .expect("icon manager")
        .clone();
    let icon = icon_mgr.create_icon(&qh, ());
    icon.set_name("pending-icon".to_owned());

    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let region = compositor.create_region(&qh, ());
    region.add(0, 0, 50, 40);

    // Stage pending requests across multiple double-buffered protocols WITHOUT
    // calling `surface.commit()`.
    toplevel.set_min_size(320, 240);
    toplevel.set_max_size(640, 480);
    xdg_surface.set_window_geometry(10, 10, 100, 80);
    viewport.set_destination(120, 90);
    surface.set_input_region(Some(&region));
    tearing.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
    icon_mgr.set_icon(&toplevel, Some(&icon));
    h.pump();

    let view = h.state.views.get(id).expect("view");
    assert_eq!(view.min_size(), (0, 0));
    assert_eq!(view.natural_size(), (160, 120));
    assert_eq!(view.icon, None);
    let wl_root = view.surface().expect("wl_surface");
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));

    // Commit applies all staged double-buffered properties atomically.
    surface.commit();
    h.pump();

    let view = h.state.views.get(id).expect("view");
    assert_eq!(view.min_size(), (320, 240));
    assert_eq!(view.natural_size(), (100, 80));
    assert_eq!(view.icon.as_deref(), Some("pending-icon"));
    assert!(h.state.tearing_state.wants_tearing(&wl_root));

    // Destroying wp_tearing_control_v1 also stages double-buffered vsync reset
    // until the next commit.
    tearing.destroy();
    h.pump();
    assert!(
        h.state.tearing_state.wants_tearing(&wl_root),
        "tearing hint must not clear before commit after control destroy"
    );
    surface.commit();
    h.pump();
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));
}

#[test]
fn pre_initial_commit_requests_defer_configure_and_resolve_decorate_rule() {
    let mut h = Harness::new("pre-init-rule");
    h.state.config.rules = Some(serde_json::json!([
        { "app_id": "rule-csd", "decorate": false }
    ]));

    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    let decoration_manager = h
        .client
        .decoration_manager
        .as_ref()
        .expect("decoration manager")
        .clone();

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    let decoration = decoration_manager.get_toplevel_decoration(&toplevel, &qh, ());

    // Stage requests BEFORE the initial wl_surface.commit: none of these may
    // emit a premature xdg_surface.configure or freeze a pre-app_id mode.
    decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    toplevel.set_fullscreen(None);
    toplevel.set_maximized();
    toplevel.set_app_id("rule-csd".to_owned());
    h.pump();

    assert!(
        h.client.configure_serials.is_empty(),
        "must not emit xdg_surface.configure before initial commit: {:?}",
        h.client.configure_serials
    );
    assert!(
        h.client.decoration_modes.is_empty(),
        "must not emit decoration configure before initial commit: {:?}",
        h.client.decoration_modes
    );

    // Initial unbuffered commit now receives one configure carrying the
    // app_id-matched ClientSide decoration mode and both requested states.
    surface.commit();
    h.pump();

    assert_eq!(h.client.configure_serials.len(), 1);
    assert_eq!(
        h.client.decoration_modes.last().copied(),
        Some(zxdg_toplevel_decoration_v1::Mode::ClientSide)
    );
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Fullscreen));
    assert!(h
        .client
        .last_toplevel_states
        .contains(&xdg_toplevel::State::Maximized));

    drop((decoration, toplevel, xdg_surface, surface));
}

#[test]
fn blocked_commit_isolates_double_buffered_tearing_color_and_representation() {
    let mut h = Harness::new("tx-isolation");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    // A toplevel that never attaches a buffer: with no committed contents the
    // protocol's commit-time pixel-format check does not apply ("if contents
    // exist"), so the Bt709 declaration is valid without a YCbCr buffer while
    // the view still gives the test its server-side wl_surface handle.
    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_app_id("cfg-tx-iso".to_owned());
    surface.commit();
    h.pump();
    let serial = h.client.configure_serials.pop().expect("initial configure");
    xdg_surface.ack_configure(serial);
    let id = h
        .state
        .views
        .iter()
        .find(|v| v.app_id() == "cfg-tx-iso")
        .expect("view")
        .id;
    let wl_root = h.state.views.get(id).unwrap().surface().unwrap();

    let tearing_mgr = h
        .client
        .tearing_manager
        .as_ref()
        .expect("tearing manager")
        .clone();
    let tearing = tearing_mgr.get_tearing_control(&surface, &qh, ());
    let color_mgr = h
        .client
        .color_manager
        .as_ref()
        .expect("color manager")
        .clone();
    let color_surf = color_mgr.get_surface(&surface, &qh, ());
    let desc_scrgb = color_mgr.create_windows_scrgb(&qh, ());
    let rep_mgr = h
        .client
        .color_rep_manager
        .as_ref()
        .expect("color representation manager")
        .clone();
    let rep_surf = rep_mgr.get_surface(&surface, &qh, ());
    h.pump();

    // Queue commit N with tearing=Async, scRGB colour description, and Bt709
    // YCbCr representation while holding it behind a blocker (simulating
    // wp_fifo_v1 / sync transaction).
    let barrier = Barrier::new(false);
    add_blocker(&wl_root, barrier.clone());

    tearing.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
    color_surf.set_image_description(
        &desc_scrgb,
        wayland_protocols::wp::color_management::v1::client::wp_color_manager_v1::RenderIntent::Perceptual,
    );
    rep_surf.set_coefficients_and_range(
        wp_color_representation_surface_v1::Coefficients::Bt709,
        wp_color_representation_surface_v1::Range::Limited,
    );
    surface.commit();
    h.pump();

    // Commit N is still blocked: none of its state may be committed yet.
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));
    let committed_color = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_management::SurfaceColor>()
            .and_then(|c| c.0.lock().ok().and_then(|s| *s))
    });
    assert_eq!(committed_color, None);

    // Stage frame N+1 requests WITHOUT committing them while commit N is still
    // queued in its blocked Transaction.
    tearing.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Vsync);
    color_surf.unset_image_description();
    rep_surf.destroy();
    h.pump();

    // Release commit N: Transaction N must apply N's snapshotted Async/scRGB/Bt709
    // state rather than leaking N+1's uncommitted Vsync/unset/destroy!
    barrier.signal();
    let dh = h.state.display_handle.clone();
    h.client_state
        .compositor_state
        .blocker_cleared(&mut h.state, &dh);
    h.pump();

    assert!(
        h.state.tearing_state.wants_tearing(&wl_root),
        "blocked commit N must apply snapshotted Async tearing hint"
    );
    let color_after_n = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_management::SurfaceColor>()
            .and_then(|c| c.0.lock().ok().and_then(|s| *s))
    });
    assert!(
        color_after_n.is_some(),
        "blocked commit N must apply snapshotted scRGB color description"
    );
    let rep_after_n = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_representation::SurfaceRepresentation>()
            .and_then(|r| r.0.lock().ok().and_then(|s| *s))
    });
    assert!(
        rep_after_n.is_some_and(|r| !r.is_empty()),
        "blocked commit N must apply snapshotted YCbCr representation"
    );

    // Recreate wp_color_representation_surface_v1 AFTER rep_surf.destroy() (which
    // staged None for frame N+1), set PremultipliedElectrical alpha, and commit an
    // RGB SHM buffer: must NOT resurrect commit N's Bt709 YCbCr coefficients or
    // raise PixelFormat protocol error.
    let rep_surf2 = rep_mgr.get_surface(&surface, &qh, ());
    rep_surf2
        .set_alpha_mode(wp_color_representation_surface_v1::AlphaMode::PremultipliedElectrical);
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let buffer2 = make_shm_buffer(&shm, &qh, 120, 90, "tx-rgb");
    surface.attach(Some(&buffer2), 0, 0);
    surface.commit();
    h.try_pump()
        .expect("recreated color representation after destroy must not resurrect YCbCr");

    let rep_after_n1 = with_states(&wl_root, |states| {
        states
            .data_map
            .get::<crate::color_representation::SurfaceRepresentation>()
            .and_then(|r| r.0.lock().ok().and_then(|s| *s))
    });
    assert!(
        rep_after_n1.is_none_or(|r| r.is_empty()),
        "recreated representation after destroy must commit empty, got {rep_after_n1:?}"
    );
    assert!(!h.state.tearing_state.wants_tearing(&wl_root));

    drop((
        buffer2,
        rep_surf2,
        desc_scrgb,
        color_surf,
        tearing,
        toplevel,
        xdg_surface,
        surface,
    ));
}

#[test]
fn wp_viewport_transformed_crop_unset_destroy_and_unmap_remap() {
    let mut h = Harness::new("vp-transform");
    let (id, surface, xdg_surface, _toplevel, buffer1) = h.create_and_map(200, 100, "vp-tf-1");
    let qh = h.queue.handle();
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let viewporter = h.client.viewporter.as_ref().expect("viewporter").clone();
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    let wl_root = h.state.views.get(id).unwrap().surface().unwrap();

    // 200x100 buffer with scale=2 and 90deg transform => 50x100 logical buffer bounds.
    let buffer2 = make_shm_buffer(&shm, &qh, 200, 100, "vp-tf-2");
    surface.attach(Some(&buffer2), 0, 0);
    surface.set_buffer_scale(2);
    surface.set_buffer_transform(wayland_client::protocol::wl_output::Transform::_90);
    viewport.set_source(10.0, 20.0, 30.0, 40.0);
    viewport.set_destination(60, 80);
    surface.commit();
    h.pump();

    let view_after_tf = with_renderer_surface_state(&wl_root, |s| s.view()).flatten();
    let sv = view_after_tf.expect("valid transformed SurfaceView");
    assert_eq!(sv.src.loc, Point::from((10.0, 20.0)));
    assert_eq!(sv.src.size, (30.0, 40.0).into());
    assert_eq!(sv.dst, (60, 80).into());

    // Unset source + destination via -1 restores rotated 50x100 logical buffer bounds.
    viewport.set_source(-1.0, -1.0, -1.0, -1.0);
    viewport.set_destination(-1, -1);
    surface.commit();
    h.pump();
    let sv_unset = with_renderer_surface_state(&wl_root, |s| s.view())
        .flatten()
        .expect("unset SurfaceView");
    assert_eq!(sv_unset.src.size, (50.0, 100.0).into());
    assert_eq!(sv_unset.dst, (50, 100).into());

    // Null-buffer unmap clears SurfaceView and unmaps view; destroy + remap restores cleanly.
    viewport.destroy();
    surface.attach(None, 0, 0);
    surface.commit();
    h.pump();
    assert!(!h.state.views.get(id).unwrap().mapped);
    assert!(with_renderer_surface_state(&wl_root, |s| s.view())
        .flatten()
        .is_none());

    // Re-map after null-buffer unmap (fresh unbuffered commit -> initial configure -> ack + buffer).
    surface.set_buffer_scale(1);
    surface.set_buffer_transform(wayland_client::protocol::wl_output::Transform::Normal);
    surface.commit();
    h.pump();
    let serial = h
        .client
        .configure_serials
        .pop()
        .expect("reconfigure after unmap");
    xdg_surface.ack_configure(serial);
    surface.attach(Some(&buffer1), 0, 0);
    surface.commit();
    h.pump();
    assert!(h.state.views.get(id).unwrap().mapped);
    let sv_remapped = with_renderer_surface_state(&wl_root, |s| s.view())
        .flatten()
        .expect("remapped SurfaceView");
    assert_eq!(sv_remapped.dst, (200, 100).into());
}

#[test]
fn wp_viewport_invalid_commits_clear_surface_view_and_raise_errors() {
    // Case A: Out-of-buffer source rect must raise OutOfBuffer and leave SurfaceView = None.
    {
        let mut h = Harness::new("vp-oob");
        let (id, surface, _xdg, _top, _buf) = h.create_and_map(100, 100, "vp-oob");
        let qh = h.queue.handle();
        let vp = h
            .client
            .viewporter
            .as_ref()
            .expect("viewporter")
            .get_viewport(&surface, &qh, ());
        let wl_root = h.state.views.get(id).unwrap().surface().unwrap();

        vp.set_source(50.0, 50.0, 100.0, 100.0);
        surface.commit();
        let _ = h.connection.flush();
        let _ = h
            .event_loop
            .dispatch(Duration::from_millis(1), &mut h.state);
        assert!(
            with_renderer_surface_state(&wl_root, |s| s.view())
                .flatten()
                .is_none(),
            "invalid OutOfBuffer commit must clear SurfaceView immediately at commit"
        );
        assert!(
            h.state.views.get(id).is_none_or(|v| !v.mapped),
            "invalid OutOfBuffer commit must unmap or tear down the view"
        );
        assert!(h.try_pump().is_err(), "OutOfBuffer must fail client");
    }

    // Case B: Non-integer source size without destination size (BadSize) must fail client
    // and must not install a truncated SurfaceView.
    {
        let mut h = Harness::new("vp-badsize");
        let qh = h.queue.handle();
        let compositor = h.client.compositor.as_ref().expect("compositor").clone();
        let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
        let shm = h.client.shm.as_ref().expect("shm").clone();
        let surface = compositor.create_surface(&qh, ());
        let vp = h
            .client
            .viewporter
            .as_ref()
            .expect("viewporter")
            .get_viewport(&surface, &qh, ());
        let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
        let top = xdg.get_toplevel(&qh, ());
        top.set_app_id("cfg-vp-badsize".to_owned());
        surface.commit();
        h.pump();

        let serial = h.client.configure_serials.pop().expect("initial configure");
        xdg.ack_configure(serial);
        let buf = make_shm_buffer(&shm, &qh, 100, 100, "vp-badsize");
        surface.attach(Some(&buf), 0, 0);
        vp.set_source(0.0, 0.0, 10.5, 10.5);
        surface.commit();
        let _ = h.connection.flush();
        let _ = h
            .event_loop
            .dispatch(Duration::from_millis(1), &mut h.state);
        assert!(
            h.state
                .views
                .iter()
                .find(|v| v.app_id() == "cfg-vp-badsize")
                .and_then(|v| v.surface())
                .and_then(|s| with_renderer_surface_state(&s, |rs| rs.view()).flatten())
                .is_none(),
            "BadSize commit must not leave a truncated SurfaceView"
        );
        assert!(h.try_pump().is_err(), "BadSize must fail client");
    }

    // Case C: Transform::_90 rotates 200x100 -> 100x200; source width 150 must trigger OutOfBuffer & clear SurfaceView.
    {
        let mut h = Harness::new("vp-rot-oob");
        let (id, surface, _xdg, _top, buf) = h.create_and_map(200, 100, "vp-rot-oob");
        let qh = h.queue.handle();
        let vp = h
            .client
            .viewporter
            .as_ref()
            .expect("viewporter")
            .get_viewport(&surface, &qh, ());
        let wl_root = h.state.views.get(id).unwrap().surface().unwrap();

        surface.attach(Some(&buf), 0, 0);
        surface.set_buffer_transform(wayland_client::protocol::wl_output::Transform::_90);
        vp.set_source(0.0, 0.0, 150.0, 100.0);
        surface.commit();
        let _ = h.connection.flush();
        let _ = h
            .event_loop
            .dispatch(Duration::from_millis(1), &mut h.state);
        assert!(
            with_renderer_surface_state(&wl_root, |s| s.view())
                .flatten()
                .is_none(),
            "OutOfBuffer on rotated buffer must clear SurfaceView immediately at commit"
        );
        assert!(
            h.try_pump().is_err(),
            "source width exceeding rotated buffer must raise OutOfBuffer"
        );
    }

    // Case D: a transform-only commit (no new buffer attached) must be
    // validated against the buffer's dimensions under the *new* transform,
    // not the size the previous commit remembered. 200x100 unrotated with a
    // 150-wide source is in bounds; rotating after the fact makes the
    // logical buffer 100x200 and the same source out of buffer, with no
    // buffer attached on the offending commit.
    {
        let mut h = Harness::new("vp-rot-only-oob");
        let (id, surface, _xdg, _top, _buf) = h.create_and_map(200, 100, "vp-rot-only-oob");
        let qh = h.queue.handle();
        let vp = h
            .client
            .viewporter
            .as_ref()
            .expect("viewporter")
            .get_viewport(&surface, &qh, ());
        let wl_root = h.state.views.get(id).unwrap().surface().unwrap();

        vp.set_source(0.0, 0.0, 150.0, 100.0);
        surface.commit();
        h.pump();
        assert!(
            with_renderer_surface_state(&wl_root, |s| s.view())
                .flatten()
                .is_some(),
            "the 150-wide source is in bounds for the unrotated 200x100 buffer"
        );

        surface.set_buffer_transform(wayland_client::protocol::wl_output::Transform::_90);
        surface.commit();
        let _ = h.connection.flush();
        let _ = h
            .event_loop
            .dispatch(Duration::from_millis(1), &mut h.state);
        assert!(
            with_renderer_surface_state(&wl_root, |s| s.view())
                .flatten()
                .is_none(),
            "OutOfBuffer on a transform-only commit must clear SurfaceView"
        );
        assert!(
            h.try_pump().is_err(),
            "the source exceeding the newly rotated buffer must raise OutOfBuffer"
        );
    }
}

#[test]
fn clipped_popup_and_scaled_subsurface_hit_testing_align() {
    let mut h = Harness::new("clip-sub-popup");
    let (id, root_surface, root_xdg, _toplevel, _root_buf) = h.create_and_map(200, 200, "csp-root");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let subcomp = h
        .client
        .subcompositor
        .as_ref()
        .expect("subcompositor")
        .clone();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    let viewporter = h.client.viewporter.as_ref().expect("viewporter").clone();
    let shm = h.client.shm.as_ref().expect("shm").clone();

    // Child subsurface at (-20, -10) with wp_viewport scaling 40x40 -> 60x60.
    let sub_surface = compositor.create_surface(&qh, ());
    let sub = subcomp.get_subsurface(&sub_surface, &root_surface, &qh, ());
    sub.set_position(-20, -10);
    sub.set_desync();
    let sub_vp = viewporter.get_viewport(&sub_surface, &qh, ());
    sub_vp.set_source(0.0, 0.0, 40.0, 40.0);
    sub_vp.set_destination(60, 60);
    let sub_buf = make_shm_buffer(&shm, &qh, 80, 80, "csp-sub");
    sub_surface.attach(Some(&sub_buf), 0, 0);
    sub_surface.commit();
    root_xdg.set_window_geometry(0, 0, 200, 200);
    root_surface.commit();
    h.pump();

    // Place window at (100, 100) scaled by 0.5 with unscaled clip covering x in [100..150).
    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(100),
                y: Some(100),
                width: Some(200),
                height: Some(200),
            },
            scale: Some(0.5),
            clip: Some(viewport_ipc::geometry::PartialBox {
                x: Some(100),
                y: Some(100),
                width: Some(50),
                height: Some(200),
            }),
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();

    // Attach an xdg_popup anchored outside the clip (anchor_rect x=150..200, popup size 80x40 -> window-local x=150..230).
    let pos = wm_base.create_positioner(&qh, ());
    pos.set_size(80, 40);
    pos.set_anchor_rect(150, 20, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let popup_surface = compositor.create_surface(&qh, ());
    let popup_xdg = wm_base.get_xdg_surface(&popup_surface, &qh, ());
    let _popup = popup_xdg.get_popup(Some(&root_xdg), &pos, &qh, ());
    popup_surface.commit();
    h.pump();
    let popup_serial = h.client.configure_serials.pop().expect("popup configure");
    popup_xdg.ack_configure(popup_serial);
    let popup_buf = make_shm_buffer(&shm, &qh, 80, 40, "csp-popup");
    popup_surface.attach(Some(&popup_buf), 0, 0);
    popup_surface.commit();
    h.pump();

    // Screen pos (110, 110) maps under scale 0.5 about (100, 100) to unscaled (120, 120):
    // inside clip [100..150), over subsurface at (-20, -10) => subsurface-local (40, 30).
    let screen_sub = Point::from((110.0, 110.0));
    let (hit_sub, origin_sub) = h
        .state
        .surface_under(screen_sub)
        .expect("hit scaled subsurface inside clip");
    let wl_sub = h.state.views.get(id).unwrap().surface().unwrap();
    assert_ne!(hit_sub, wl_sub, "subsurface should win over root");
    let local_sub = screen_sub - origin_sub;
    assert!((local_sub.x - 40.0).abs() < 1e-6 && (local_sub.y - 30.0).abs() < 1e-6);

    // Screen pos (140, 150) maps to unscaled (180, 200), outside clip [100..150) and away from popup => None.
    assert!(
        h.state.surface_under(Point::from((140.0, 150.0))).is_none(),
        "clipped-out toplevel must not receive hit"
    );

    // Screen pos (190, 120) maps to unscaled (280, 140), outside clip x=[100..150) BUT inside popup (x=160..240, y=30..70) => hits popup!
    // Wait: popup anchor (150,20) size (10,10) BottomRight => popup top-left at window-local (160, 30) -> layout (260, 130).
    // At scale 0.5 about (100,100), popup layout (280, 140) sits at screen (190, 120), popup-local (20, 10).
    let screen_popup = Point::from((190.0, 120.0));
    let (hit_popup, origin_popup) = h
        .state
        .surface_under(screen_popup)
        .expect("popup overflowing non-empty clip must still be hit");
    assert_ne!(hit_popup, hit_sub);
    assert_ne!(hit_popup, wl_sub);
    let local_popup = screen_popup - origin_popup;
    assert!(
        (local_popup.x - 20.0).abs() < 1e-6 && (local_popup.y - 10.0).abs() < 1e-6,
        "popup-local {local_popup:?} mismatch"
    );
}

#[test]
fn scaled_window_pointer_confinement_respects_view_scale() {
    let mut h = Harness::new("scaled-confine");
    let (id, surface, _xdg, _top, _buf) = h.create_and_map(400, 300, "sc-conf");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let constraints = h
        .client
        .constraints
        .as_ref()
        .expect("pointer constraints")
        .clone();
    let pointer = h.client.pointer.as_ref().expect("pointer").clone();

    let region = compositor.create_region(&qh, ());
    region.add(0, 0, 200, 100);
    let _confined = constraints.confine_pointer(
        &surface,
        &pointer,
        Some(&region),
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    surface.commit();
    h.pump();

    // Place window at (100, 100) with scale=0.5 (visual region is [100..200, 100..150)).
    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(100),
                y: Some(100),
                width: Some(400),
                height: Some(300),
            },
            scale: Some(0.5),
            clip: None,
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();

    // Focus window so `may_capture` activates the pointer constraint.
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id });
    // Park pointer inside the scaled region at screen (150, 125) -> surface-local (100, 50).
    h.state.inject_pointer(150.0, 125.0);
    h.pump();
    assert_eq!(h.client.pointer_pos, Some((100.0, 50.0)));

    // Move by large relative delta: confinement must hold cursor at screen (199.5, 149.5)
    // => surface-local (199.0, 99.0), without escaping to unscaled (299, 199).
    h.state.inject_pointer_relative(500.0, 500.0);
    h.pump();
    let seat_ptr = h.state.seat.get_pointer().expect("seat pointer");
    let loc = seat_ptr.current_location();
    assert!(
        (loc.x - 199.5).abs() < 1e-6 && (loc.y - 149.5).abs() < 1e-6,
        "confined screen location {loc:?} drifted from (199.5, 149.5)"
    );
    let client_pos = h.client.pointer_pos.expect("client pointer pos");
    assert!(
        (client_pos.0 - 199.0).abs() < 1e-4 && (client_pos.1 - 99.0).abs() < 1e-4,
        "client received {client_pos:?}, expected (199.0, 99.0)"
    );
}

#[test]
fn csd_and_clipped_warp_pointer_do_not_drift_or_escape() {
    let mut h = Harness::new("csd-warp");
    let (id, surface, xdg, _top, _buf) = h.create_and_map(840, 640, "csd-warp");
    // 20px CSD shadow margin around 800x600 content.
    xdg.set_window_geometry(20, 20, 800, 600);
    surface.commit();
    h.pump();

    // Place window at (100, 100), scale=0.5, clip unscaled x in [100..850)
    // (screen x in [100..475)), leaving right 50px [850..900) clipped out.
    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(100),
                y: Some(100),
                width: Some(800),
                height: Some(600),
            },
            scale: Some(0.5),
            clip: Some(viewport_ipc::geometry::PartialBox {
                x: Some(100),
                y: Some(100),
                width: Some(750),
                height: Some(600),
            }),
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();

    // Park pointer inside content at screen (150, 150):
    // unscaled = (200, 200), render_location = (80, 80) -> surface-local (120, 120).
    h.state.inject_pointer(150.0, 150.0);
    h.pump();
    assert_eq!(h.client.pointer_pos, Some((120.0, 120.0)));
    let enter_serial = h.client.pointer_enter_serial.expect("enter serial");
    let warp = h
        .client
        .pointer_warp
        .as_ref()
        .expect("pointer warp")
        .clone();
    let pointer = h.client.pointer.as_ref().expect("pointer").clone();

    // Valid warp into bottom-right content inside clip: surface-local (740, 610)
    // (note: >600 height, so valid in 840x640 CSD surface, and inside 800x600 content!)
    // -> unscaled (820, 690) -> screen (460, 395).
    warp.warp_pointer(&surface, &pointer, 740.0, 610.0, enter_serial);
    h.pump();
    let loc = h.state.seat.get_pointer().unwrap().current_location();
    assert!(
        (loc.x - 460.0).abs() < 1e-4 && (loc.y - 395.0).abs() < 1e-4,
        "CSD scaled warp landed at {loc:?}, expected (460, 395)"
    );
    let client_pos = h.client.pointer_pos.expect("warped pointer pos");
    assert!(
        (client_pos.0 - 740.0).abs() < 1e-4 && (client_pos.1 - 610.0).abs() < 1e-4,
        "client received {client_pos:?} after warp, expected (740.0, 610.0)"
    );

    // Warp into surface-local (810, 610) -> unscaled x = 890 >= 850 (clipped out!):
    // must be refused rather than leaving the surface.
    warp.warp_pointer(&surface, &pointer, 810.0, 610.0, enter_serial);
    h.pump();
    let loc_after_refusal = h.state.seat.get_pointer().unwrap().current_location();
    assert!(
        (loc_after_refusal.x - 460.0).abs() < 1e-4 && (loc_after_refusal.y - 395.0).abs() < 1e-4,
        "clipped warp escaped to {loc_after_refusal:?}"
    );
}

#[test]
fn scaled_popup_confinement_respects_parent_view_scale_and_focus() {
    let mut h = Harness::new("scaled-popup-confine");
    let (id, root_surface, root_xdg, _top, _buf) = h.create_and_map(400, 300, "spc-root");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let constraints = h
        .client
        .constraints
        .as_ref()
        .expect("pointer constraints")
        .clone();
    let pointer = h.client.pointer.as_ref().expect("pointer").clone();

    root_xdg.set_window_geometry(0, 0, 400, 300);
    root_surface.commit();
    h.pump();

    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(100),
                y: Some(100),
                width: Some(400),
                height: Some(300),
            },
            scale: Some(0.5),
            clip: None,
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();

    // Create popup at window-local (100, 100) -> layout (200, 200) -> screen (150, 150).
    let pos = wm_base.create_positioner(&qh, ());
    pos.set_size(200, 100);
    pos.set_anchor_rect(90, 90, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let popup_surface = compositor.create_surface(&qh, ());
    let popup_xdg = wm_base.get_xdg_surface(&popup_surface, &qh, ());
    let _popup = popup_xdg.get_popup(Some(&root_xdg), &pos, &qh, ());
    popup_surface.commit();
    h.pump();
    let popup_serial = h.client.configure_serials.pop().expect("popup configure");
    popup_xdg.ack_configure(popup_serial);
    let popup_buf = make_shm_buffer(&shm, &qh, 200, 100, "spc-popup");
    popup_surface.attach(Some(&popup_buf), 0, 0);

    let region = compositor.create_region(&qh, ());
    region.add(0, 0, 100, 60);
    let _confined = constraints.confine_pointer(
        &popup_surface,
        &pointer,
        Some(&region),
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    popup_surface.commit();
    h.pump();

    let (id_other, _other_s, _other_x, _other_t, _other_b) =
        h.create_and_map(200, 200, "spc-other");
    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id: id_other,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(700),
                y: Some(100),
                width: Some(200),
                height: Some(200),
            },
            scale: None,
            clip: None,
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();

    // While another window holds keyboard focus, the popup's parent view is unfocused,
    // so popup confinement must NOT activate or clamp.
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id: id_other });
    h.state.inject_pointer(175.0, 165.0);
    h.pump();
    h.state.inject_pointer_relative(500.0, 500.0);
    h.pump();
    assert!(
        h.state.remembered_confinement.is_none(),
        "unfocused popup must not activate confinement"
    );

    // Focus parent view -> park inside popup at screen (175, 165) (popup-local (50, 30)) ->
    // relative move clamps to screen (199.5, 179.5) (popup-local (99.0, 59.0)).
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id });
    h.state.inject_pointer(175.0, 165.0);
    h.pump();
    assert_eq!(h.client.pointer_pos, Some((50.0, 30.0)));
    h.state.inject_pointer_relative(500.0, 500.0);
    h.pump();
    let loc = h.state.seat.get_pointer().unwrap().current_location();
    assert!(
        (loc.x - 199.5).abs() < 1e-6 && (loc.y - 179.5).abs() < 1e-6,
        "scaled popup confinement drifted to {loc:?}"
    );
    assert!(h.state.remembered_confinement.is_some());

    // Moving focus to another view clears both remembered confinement and the
    // active popup constraint held on the owning view's popup.
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id: id_other });
    assert!(
        h.state.remembered_confinement.is_none(),
        "unfocusing owning view must clear popup's remembered_confinement"
    );
}

/// A confinement that is torn down and rebuilt mid-capture still holds the
/// cursor.
///
/// Xwayland's grab mirror is destroyed and rebuilt during a capture, and a
/// motion that lands in that window resolves to no confinement at all — the
/// surface under the cursor carries no constraint of its own yet. The last
/// region a motion did resolve (`remembered_confinement`) is the only thing
/// standing between that gap and a free move: without it the cursor kept the
/// delta and crossed onto the next monitor at the output edge
/// (`FIXES` #57).
///
/// The rebuilt surface here is a fresh popup over the cursor: it is a live
/// surface with no constraint on it, which is what the rebuild window looks
/// like from the hit test's side. The window itself never moved, so the
/// memory is still anchored when the motion arrives.
#[test]
fn a_rebuilt_confinement_keeps_the_cursor_held_mid_capture() {
    let mut h = Harness::new("rebuilt-confine");
    let (id, root_surface, root_xdg, _top, _buf) = h.create_and_map(400, 300, "rb-root");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let constraints = h
        .client
        .constraints
        .as_ref()
        .expect("pointer constraints")
        .clone();
    let pointer = h.client.pointer.as_ref().expect("pointer").clone();

    root_xdg.set_window_geometry(0, 0, 400, 300);
    root_surface.commit();
    h.pump();

    // Window at (100, 500), 400x300, confined to its own (0, 0, 200, 200) box
    // — screen (100..300, 500..700).
    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(100),
                y: Some(500),
                width: Some(400),
                height: Some(300),
            },
            scale: None,
            clip: None,
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();

    let region = compositor.create_region(&qh, ());
    region.add(0, 0, 200, 200);
    let _confined = constraints.confine_pointer(
        &root_surface,
        &pointer,
        Some(&region),
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    root_surface.commit();
    h.pump();

    // Park inside the region, then take one step so the constraint activates
    // and the compositor resolves — and remembers — the region.
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id });
    h.state.inject_pointer(210.0, 610.0);
    h.pump();
    h.state.inject_pointer_relative(1.0, 1.0);
    h.pump();
    assert!(
        h.state.remembered_confinement.is_some(),
        "the constraint was never resolved, so there is nothing to hold"
    );
    assert_eq!(
        h.state.seat.get_pointer().unwrap().current_location(),
        Point::from((211.0, 611.0)),
        "the pointer did not land where it was sent"
    );

    // The rebuild: a fresh surface over the cursor, carrying no constraint of
    // its own. Its positioner puts it at window-local (110, 110), i.e. screen
    // (210, 610) — the pointer's own corner.
    let pos = wm_base.create_positioner(&qh, ());
    pos.set_size(200, 200);
    pos.set_anchor_rect(100, 100, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let mirror_surface = compositor.create_surface(&qh, ());
    let mirror_xdg = wm_base.get_xdg_surface(&mirror_surface, &qh, ());
    let _mirror = mirror_xdg.get_popup(Some(&root_xdg), &pos, &qh, ());
    mirror_surface.commit();
    h.pump();
    let mirror_serial = h.client.configure_serials.pop().expect("popup configure");
    mirror_xdg.ack_configure(mirror_serial);
    let mirror_buffer = make_shm_buffer(&shm, &qh, 200, 200, "rb-mirror");
    mirror_surface.attach(Some(&mirror_buffer), 0, 0);
    mirror_surface.commit();
    h.pump();

    // A motion that lands on it resolves to no confinement — this is the
    // moment `remembered_confinement` exists for. The cursor may not take the
    // delta: it stays inside the region the client nominated.
    h.state.inject_pointer_relative(1.0, 1.0);
    h.pump();
    assert_eq!(
        h.state.seat.get_pointer().unwrap().current_location(),
        Point::from((212.0, 612.0)),
        "a step inside the region must still be allowed"
    );
    // Popup-local (2, 2) for a cursor at screen (212, 612) on a surface whose
    // top-left is (210, 610): the rebuild surface is what the pointer is on,
    // not the window it belongs to. Root-local coordinates here would mean
    // this never reached the rebuild window at all.
    assert_eq!(
        h.client.pointer_pos,
        Some((2.0, 2.0)),
        "the cursor did not land on the rebuilt surface, so this is not the \
         rebuild window"
    );

    // And a push for the next monitor: with no memory this lands at the
    // output edge, (1919, 1079). The remembered region holds it at its own
    // far corner instead.
    h.state.inject_pointer_relative(1500.0, 800.0);
    h.pump();
    let loc = h.state.seat.get_pointer().unwrap().current_location();
    assert_eq!(
        loc,
        Point::from((299.0, 699.0)),
        "the rebuilt confinement let the cursor leave its region: {loc:?}"
    );
    assert_eq!(
        h.client.pointer_pos,
        Some((89.0, 89.0)),
        "the client was told the cursor left the region"
    );
}

/// `game-or-video` VRR follows the content type a window declares, and the
/// declaration is not always on the toplevel: `View::content_type` walks the
/// whole tree because the painting surface is the one that carries it. The
/// commit that carries it can be the painting surface's alone — a desynced
/// subsurface commits without its parent — so the cached value the frame path
/// reads has to be resolved through the tree, not through the surface that
/// happened to commit.
#[test]
fn game_content_type_on_a_desynced_subsurface_reaches_the_view_cache_and_vrr() {
    use wayland_protocols::wp::content_type::v1::client::wp_content_type_v1::Type;

    let mut h = Harness::new("content-sub");
    let (id, root_surface, _xdg_surface, _toplevel, _root_buf) =
        h.create_and_map(200, 150, "content-sub");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let subcomp = h
        .client
        .subcompositor
        .as_ref()
        .expect("subcompositor")
        .clone();
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let content_type_manager = h
        .client
        .content_type_manager
        .as_ref()
        .expect("wp_content_type_manager_v1")
        .clone();

    // On the unit output under `game-or-video`, the answer is the content
    // type and nothing else.
    h.layout(id, 200, 150, false);
    h.state.output_vrr.insert(
        "UNIT-1".to_owned(),
        viewport_ipc::event::VrrMode::GameOrVideo,
    );
    h.pump();
    assert!(
        !h.state.desired_vrr(&h._output),
        "a window with no content type must not ask for VRR"
    );

    // A subsurface paints the game, desynced so its own commit is the only
    // commit the compositor sees for it.
    let sub_surface = compositor.create_surface(&qh, ());
    let sub = subcomp.get_subsurface(&sub_surface, &root_surface, &qh, ());
    sub.set_position(0, 0);
    sub.set_desync();
    let sub_buf = make_shm_buffer(&shm, &qh, 200, 150, "content-sub-child");
    sub_surface.attach(Some(&sub_buf), 0, 0);
    sub_surface.commit();
    h.pump();

    let content_type = content_type_manager.get_surface_content_type(&sub_surface, &qh, ());
    content_type.set_content_type(Type::Game);
    sub_surface.commit();
    h.pump();

    assert_eq!(
        h.state.views.get(id).expect("view").content,
        "game",
        "a content type declared inside the window must reach the view's cache"
    );
    assert!(
        h.state.desired_vrr(&h._output),
        "game-or-video VRR must follow a content type the subsurface declared"
    );
}

/// `desired_vrr` under the `Fullscreen` policy follows the *acknowledged*
/// fullscreen state — what is drawn — not the pending request.
///
/// The pending bit (`wants_fullscreen`) is set from the moment the
/// compositor decides, while the window is still drawn at its tiled size on
/// its old output; the acknowledged bit (`is_fullscreen`) is set only when
/// the client commits the configure that made it fullscreen. Auto-HDR was
/// already fixed to read the acknowledged one; VRR read the pending one, so
/// asking for fullscreen turned adaptive sync on for a window that was not
/// fullscreen yet — and, once a fullscreen window was asked to leave, kept
/// it on until the leave was acked. This is the same pair of facts the
/// auto-HDR test above pins, read through `desired_vrr`.
#[test]
fn fullscreen_vrr_follows_the_acknowledged_state_not_the_pending_request() {
    let mut h = Harness::new("vrr-fs-ack");
    let (id, surface, xdg_surface, _toplevel, _buffer) = h.create_and_map(120, 90, "vrr-fs-ack");
    h.layout(id, 400, 300, false);
    h.pump();
    h.state.output_vrr.insert(
        "UNIT-1".to_owned(),
        viewport_ipc::event::VrrMode::Fullscreen,
    );

    let view = h.state.views.get(id).expect("view");
    assert!(!view.wants_fullscreen() && !view.is_fullscreen());
    assert!(
        !h.state.desired_vrr(&h._output),
        "nothing fullscreen, nothing asked: no VRR"
    );

    // Asked, decided and configured — but the client has acknowledged
    // nothing, and the window is still drawn at its tiled 400x300 (which does
    // not cover the 1920x1080 output). VRR must not follow the request.
    h.client.configure_serials.clear();
    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: true,
        });
    h.pump();
    let view = h.state.views.get(id).expect("view");
    assert!(view.wants_fullscreen(), "the compositor has decided");
    assert!(!view.is_fullscreen(), "the client has acknowledged nothing");
    assert!(
        !h.state.desired_vrr(&h._output),
        "a pending fullscreen request must not turn VRR on for a window still \
         drawn tiled"
    );

    // The ack arrives, a real client commits a full-size buffer in answer
    // to the fullscreen configure, and the shell lays the window over the
    // whole output: now the acknowledged state is fullscreen and the
    // window's own geometry covers the head, so VRR follows what is drawn.
    // (`desired_vrr`'s "covers" test reads `element_geometry`, the client's
    // surface size — the surface has to actually be full-size.)
    let serial = h
        .client
        .configure_serials
        .pop()
        .expect("fullscreen configure");
    xdg_surface.ack_configure(serial);
    let qh = h.queue.handle();
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let big = make_shm_buffer(&shm, &qh, 1920, 1080, "vrr-fs-big");
    surface.attach(Some(&big), 0, 0);
    surface.commit();
    h.pump();
    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(0),
                y: Some(0),
                width: Some(1920),
                height: Some(1080),
            },
            scale: None,
            clip: None,
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();
    // `handle_request` may defer the placement to the end of an IPC batch;
    // settle it the way a real batch closes, so the space geometry below is
    // the laid-out one and not the tiled one the window still wears.
    h.state.settle();
    h.pump();
    let view = h.state.views.get(id).expect("view");
    assert!(
        view.is_fullscreen(),
        "acknowledged fullscreen after the ack"
    );
    assert!(
        h.state.desired_vrr(&h._output),
        "acknowledged fullscreen covering the head must ask for VRR"
    );

    // Asked to leave: the pending bit clears at once, but the window is
    // still drawn fullscreen until the leave configure is acked, so VRR
    // must stay on — it follows what is drawn, not the request either way.
    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: false,
        });
    h.pump();
    let view = h.state.views.get(id).expect("view");
    assert!(!view.wants_fullscreen(), "the leave has been decided");
    assert!(
        view.is_fullscreen(),
        "and not yet acknowledged: still drawn fullscreen"
    );
    assert!(
        h.state.desired_vrr(&h._output),
        "a pending un-fullscreen must not drop VRR while the window is still \
         drawn fullscreen"
    );
}

/// `desired_vrr` follows the fullscreen a window is *drawing*, not the one
/// the compositor has decided on. `wants_fullscreen` is true from the moment
/// a request lands — while the window is still drawing at whatever size it
/// had — so VRR keyed on it followed a request the client had not yet
/// acknowledged, contrary to the drawn-state rule `View::is_fullscreen`
/// documents and `auto_hdr` follows. The window here is already drawn over
/// the whole output (as a maximized window is), so the rectangle condition
/// holds throughout and only the acked state differs: no VRR while the
/// request is pending, VRR once the ack commit lands.
///
/// The test above reaches the same rule with a window still drawn tiled, so
/// its "no VRR" step is also explained by the rectangle not covering the
/// head. This one removes that explanation: the rectangle does cover the
/// output, and only the unacknowledged state keeps VRR off.
#[test]
fn desired_vrr_follows_the_acknowledged_fullscreen_not_the_pending_request() {
    let mut h = Harness::new("vrr-fs-cover");
    let (id, surface, xdg_surface, _toplevel, _buffer) =
        h.create_and_map(1920, 1080, "vrr-fs-cover");
    // Over the whole output, the way a maximized window already is when
    // fullscreen is requested on it.
    let window = h.state.views.get(id).expect("view").window.clone();
    h.state.space.map_element(window, (0, 0), false);
    h.state.output_vrr.insert(
        "UNIT-1".to_owned(),
        viewport_ipc::event::VrrMode::Fullscreen,
    );
    h.pump();
    assert!(
        !h.state.desired_vrr(&h._output),
        "no fullscreen state at all must not ask for VRR"
    );

    // Decided and configured, but nothing acknowledged yet: the pending
    // answer says fullscreen, the drawn state does not, and the rectangle
    // already covers the output — so the old reader fired here.
    h.client.configure_serials.clear();
    h.state
        .handle_request(viewport_ipc::Request::ViewFullscreen {
            id,
            fullscreen: true,
        });
    h.pump();
    let view = h.state.views.get(id).expect("view");
    assert!(
        view.wants_fullscreen(),
        "the compositor has decided on fullscreen"
    );
    assert!(
        !view.is_fullscreen(),
        "the client has acknowledged nothing: the window is not drawing fullscreen"
    );
    assert!(
        !h.state.desired_vrr(&h._output),
        "VRR must not follow a fullscreen request the client has not drawn in"
    );

    // The ack arrives with a commit, and now the drawn state is fullscreen.
    let serial = h
        .client
        .configure_serials
        .pop()
        .expect("fullscreen configure");
    xdg_surface.ack_configure(serial);
    surface.commit();
    h.pump();
    assert!(
        h.state.views.get(id).expect("view").is_fullscreen(),
        "the acknowledged state is fullscreen after the ack commit"
    );
    assert!(
        h.state.desired_vrr(&h._output),
        "fullscreen-mode VRR must follow the acknowledged fullscreen"
    );
}

fn place_view(h: &mut Harness, id: u32, x: i32, y: i32, width: i32, height: i32) {
    h.state.handle_request(viewport_ipc::Request::ViewLayout(
        viewport_ipc::request::ViewLayout {
            id,
            box_: viewport_ipc::geometry::PartialBox {
                x: Some(x),
                y: Some(y),
                width: Some(width),
                height: Some(height),
            },
            scale: None,
            clip: None,
            frame: None,
            floating: false,
            square: false,
        },
    ));
    h.pump();
}

fn constraint_is_active(h: &Harness, id: u32) -> bool {
    use smithay::wayland::pointer_constraints::with_pointer_constraint;

    let surface = h
        .state
        .views
        .get(id)
        .and_then(|view| view.surface())
        .expect("view surface");
    let pointer = h.state.seat.get_pointer().expect("seat pointer");
    with_pointer_constraint(&surface, &pointer, |constraint| {
        constraint.is_some_and(|constraint| constraint.is_active())
    })
}

/// A client whose window is under the pointer but does not hold the keyboard
/// must not be able to capture the pointer the moment it asks. The old
/// `new_constraint` activated on "pointer over the surface" alone, so a
/// background window could pin the cursor as soon as the user hovered it
/// while another window was focused.
#[test]
fn an_unfocused_window_cannot_activate_a_pointer_constraint() {
    let mut h = Harness::new("unfocused-constraint");
    let (id_a, surface_a, _xa, _ta, _ba) = h.create_and_map(400, 300, "uc-a");
    let (id_b, _sb, _xb, _tb, _bb) = h.create_and_map(400, 300, "uc-b");
    let qh = h.queue.handle();
    let constraints = h
        .client
        .constraints
        .as_ref()
        .expect("pointer constraints")
        .clone();
    let pointer = h.client.pointer.as_ref().expect("pointer").clone();
    place_view(&mut h, id_a, 10, 20, 400, 300);
    place_view(&mut h, id_b, 600, 20, 400, 300);

    // B holds the keyboard; the pointer is parked over A without a click.
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id: id_b });
    h.pump();
    assert_eq!(h.state.focused, id_b);
    h.state.inject_pointer(100.0, 100.0);
    h.pump();
    let under = h
        .state
        .surface_under((100.0, 100.0).into())
        .map(|(surface, _)| surface);
    assert_eq!(
        under,
        h.state.views.get(id_a).unwrap().surface(),
        "the pointer is over A"
    );

    let _lock = constraints.lock_pointer(
        &surface_a,
        &pointer,
        None,
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    surface_a.commit();
    h.pump();
    assert!(
        !constraint_is_active(&h, id_a),
        "an unfocused window must not activate a pointer lock on arrival"
    );

    // And the desk is not captured: a relative motion still moves the cursor.
    h.state.inject_pointer_relative(5.0, 5.0);
    h.pump();
    let seat_pointer = h.state.seat.get_pointer().unwrap();
    assert_eq!(seat_pointer.current_location(), Point::from((105.0, 105.0)));
}

/// The protocol says the intersection of the constraint's region with the
/// surface decides where the pointer must be for it to activate. A pointer
/// over the surface but outside the region must not activate it — neither at
/// creation nor on a later motion — until it enters the region.
#[test]
fn a_pointer_constraint_outside_its_region_waits_for_the_pointer_to_enter() {
    let mut h = Harness::new("constraint-region");
    let (id, surface, _xdg, _top, _buf) = h.create_and_map(400, 300, "cr-region");
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let constraints = h
        .client
        .constraints
        .as_ref()
        .expect("pointer constraints")
        .clone();
    let pointer = h.client.pointer.as_ref().expect("pointer").clone();
    place_view(&mut h, id, 10, 20, 400, 300);
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id });
    h.pump();
    // Pointer over the surface at surface-local (200, 200) — outside the
    // region the client is about to nominate.
    h.state.inject_pointer(210.0, 220.0);
    h.pump();

    let region = compositor.create_region(&qh, ());
    region.add(0, 0, 100, 100);
    let _confined = constraints.confine_pointer(
        &surface,
        &pointer,
        Some(&region),
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    surface.commit();
    h.pump();
    assert!(
        !constraint_is_active(&h, id),
        "a constraint must not activate outside its own region"
    );
    // A step that stays outside the region still leaves it inactive.
    h.state.inject_pointer_relative(1.0, 1.0);
    h.pump();
    assert!(
        !constraint_is_active(&h, id),
        "motion outside the constraint's region must not activate it"
    );

    // Once the pointer is inside the region, the next motion activates it.
    h.state.inject_pointer(60.0, 70.0);
    h.pump();
    h.state.inject_pointer_relative(1.0, 1.0);
    h.pump();
    assert!(
        constraint_is_active(&h, id),
        "a motion inside the constraint's region activates it"
    );
}

/// A locked pointer's cursor-position hint is only worth anything while the
/// lock is active: an unfocused window's inactive lock must not overwrite the
/// compositor's hint or teleport the pointer. Once the lock is active, the
/// hint lands where the client asked for it.
#[test]
fn a_cursor_position_hint_applies_only_while_its_lock_is_active() {
    let mut h = Harness::new("cursor-hint");
    let (id_a, surface_a, _xa, _ta, _ba) = h.create_and_map(400, 300, "hint-a");
    let (id_b, _sb, _xb, _tb, _bb) = h.create_and_map(400, 300, "hint-b");
    let qh = h.queue.handle();
    let constraints = h
        .client
        .constraints
        .as_ref()
        .expect("pointer constraints")
        .clone();
    let pointer = h.client.pointer.as_ref().expect("pointer").clone();
    place_view(&mut h, id_a, 10, 20, 400, 300);
    place_view(&mut h, id_b, 600, 20, 400, 300);
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id: id_b });
    h.pump();
    h.state.inject_pointer(110.0, 120.0);
    h.pump();

    let lock = constraints.lock_pointer(
        &surface_a,
        &pointer,
        None,
        zwp_pointer_constraints_v1::Lifetime::Persistent,
        &qh,
        (),
    );
    surface_a.commit();
    h.pump();
    assert!(!constraint_is_active(&h, id_a), "A is not focused yet");
    assert_eq!(
        h.state.seat.get_pointer().unwrap().current_location(),
        Point::from((110.0, 120.0))
    );

    // Inactive lock: the hint is ignored and the cursor does not move.
    lock.set_cursor_position_hint(300.0, 250.0);
    surface_a.commit();
    h.pump();
    assert!(
        h.state.cursor_position_hint.is_none(),
        "an inactive lock's hint must not overwrite the stored hint"
    );
    assert_eq!(
        h.state.seat.get_pointer().unwrap().current_location(),
        Point::from((110.0, 120.0)),
        "an inactive lock's hint must not move the cursor"
    );

    // Focus A so the lock activates over the window.
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id: id_a });
    h.pump();
    h.state.inject_pointer_relative(1.0, 1.0);
    h.pump();
    assert!(
        constraint_is_active(&h, id_a),
        "focusing A and moving over it activates its lock"
    );

    // Active lock: the hint is stored and pins the cursor at surface-local
    // (300, 250) — screen (10 + 300, 20 + 250) for the window at (10, 20).
    lock.set_cursor_position_hint(300.0, 250.0);
    surface_a.commit();
    h.pump();
    assert!(
        h.state.cursor_position_hint.is_some(),
        "an active lock's hint is stored"
    );
    let loc = h.state.seat.get_pointer().unwrap().current_location();
    assert!(
        (loc.x - 310.0).abs() < 1e-4 && (loc.y - 270.0).abs() < 1e-4,
        "the hint landed the cursor at {loc:?}, expected (310, 270)"
    );
}

// ---------------------------------------------------------------------------
// Wire tests for the popup grab / reposition, xdg drag and session-lock
// handlers, driven over the socketpair client. These pin the refusals the
// handlers owe a misbehaving or racing client: a serial that was never a
// user action, a grab that would install halfway, a drag asked for twice,
// and a lock that must take the pointer as well as the keyboard.

fn focus_view(h: &mut Harness, id: u32) {
    h.state
        .handle_request(viewport_ipc::Request::ViewFocus { id });
    h.pump();
    assert_eq!(h.state.focused, id, "focusing view {id} did not take");
}

fn keyboard_focus(
    h: &Harness,
) -> Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface> {
    h.state
        .seat
        .get_keyboard()
        .and_then(|keyboard| keyboard.current_focus())
        .map(|focus| focus.surface().clone())
}

fn make_mapped_popup(
    h: &mut Harness,
    root_xdg: &wayland_protocols::xdg::shell::client::xdg_surface::XdgSurface,
    tag: &str,
    grab_serial: Option<u32>,
) -> (
    wayland_client::protocol::wl_surface::WlSurface,
    wayland_protocols::xdg::shell::client::xdg_surface::XdgSurface,
    wayland_protocols::xdg::shell::client::xdg_popup::XdgPopup,
) {
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let pos = wm_base.create_positioner(&qh, ());
    pos.set_size(80, 40);
    pos.set_anchor_rect(10, 10, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomLeft);
    pos.set_gravity(xdg_positioner::Gravity::BottomLeft);
    let popup_surface = compositor.create_surface(&qh, ());
    let popup_xdg = wm_base.get_xdg_surface(&popup_surface, &qh, ());
    let popup = popup_xdg.get_popup(Some(root_xdg), &pos, &qh, ());
    // A grab has to be asked for before the popup's first buffer lands:
    // Smithay takes the request at the initial commit and posts
    // `invalid_grab` for one asked after the popup is mapped, which is
    // also the order real clients use.
    if let Some(serial) = grab_serial {
        let seat = h.client.seat.as_ref().expect("seat").clone();
        popup.grab(&seat, serial);
    }
    popup_surface.commit();
    h.pump();
    if h.client.popup_done {
        // The grab was refused and the popup dismissed: a real client stops
        // here, and mapping on would earn an `invalid_surface_state` error
        // from the compositor for drawing a dismissed popup.
        return (popup_surface, popup_xdg, popup);
    }
    let serial = h.client.configure_serials.pop().expect("popup configure");
    popup_xdg.ack_configure(serial);
    let popup_buf = make_shm_buffer(&shm, &qh, 80, 40, tag);
    popup_surface.attach(Some(&popup_buf), 0, 0);
    popup_surface.commit();
    h.pump();
    (popup_surface, popup_xdg, popup)
}

fn fresh_user_serial(h: &mut Harness) -> smithay::utils::Serial {
    let serial = smithay::utils::SERIAL_COUNTER.next_serial();
    h.state.note_user_action_serial(serial);
    serial
}

/// `xdg_popup.reposition` must be answered with the `repositioned` event
/// *and* a configure carrying the new geometry — a client that acked only
/// the token would keep painting at the old rectangle forever.
#[test]
fn a_repositioned_popup_gets_its_configure() {
    let mut h = Harness::new("reposition-configure");
    let (id, _surface, root_xdg, _top, _buf) = h.create_and_map(200, 150, "reposition");
    h.layout(id, 200, 150, false);
    h.pump();
    let (_ps, popup_xdg, popup) = make_mapped_popup(&mut h, &root_xdg, "reposition-popup", None);
    let _ = popup_xdg;
    h.client.popup_configures.clear();
    h.client.popup_repositioned.clear();
    h.client.configure_serials.clear();

    let qh = h.queue.handle();
    let wm_base = h.client.wm_base.as_ref().expect("wm_base").clone();
    let pos = wm_base.create_positioner(&qh, ());
    pos.set_size(80, 40);
    pos.set_anchor_rect(50, 10, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomLeft);
    pos.set_gravity(xdg_positioner::Gravity::BottomLeft);
    popup.reposition(&pos, 7);
    h.pump();

    assert_eq!(h.client.popup_repositioned, vec![7]);
    assert_eq!(
        h.client.popup_configures.len(),
        1,
        "the reposition must carry one popup configure, got {:?}",
        h.client.popup_configures
    );
    assert_eq!(
        (
            h.client.popup_configures[0].2,
            h.client.popup_configures[0].3
        ),
        (80, 40)
    );
    assert_eq!(
        h.client.configure_serials.len(),
        1,
        "and the xdg_surface configure the client acks"
    );
}

/// A popup grab naming a serial this compositor never issued for a user
/// action is refused and dismissed, and neither seat is grabbed: the
/// background-client steal the protocol's serial requirement exists to
/// stop.
#[test]
fn a_popup_grab_with_a_guessed_serial_is_refused() {
    let mut h = Harness::new("grab-guessed-serial");
    let (id_a, _sa, root_a, _ta, _ba) = h.create_and_map(200, 150, "grab-a");
    let (id_b, _sb, _root_b, _tb, _bb) = h.create_and_map(200, 150, "grab-b");
    h.layout(id_a, 200, 150, false);
    h.layout(id_b, 200, 150, false);
    h.pump();
    focus_view(&mut h, id_b);
    let root_b_surface = h.state.views.get(id_b).unwrap().surface().unwrap();

    let (_popup_surface, _px, _popup) =
        make_mapped_popup(&mut h, &root_a, "grab-guessed-popup", Some(0xDEAD_BEEF));
    h.pump();

    assert!(h.client.popup_done, "a refused grab dismisses the popup");
    let keyboard = h.state.seat.get_keyboard().expect("keyboard");
    assert!(!keyboard.is_grabbed(), "no keyboard grab was installed");
    assert_eq!(
        keyboard_focus(&h),
        Some(root_b_surface),
        "the keyboard stayed where it was"
    );
    let pointer = h.state.seat.get_pointer().expect("pointer");
    assert!(!pointer.is_grabbed(), "no pointer grab was installed");
}

/// The legitimate shape: the window the user is on answers a real button
/// press (here, its serial noted as every press is) and grabs its popup.
/// Both seats are grabbed and the keyboard follows the popup.
#[test]
fn a_focused_popup_grabs_with_a_real_user_serial() {
    let mut h = Harness::new("grab-real-serial");
    let (id, _surface, root_xdg, _top, _buf) = h.create_and_map(200, 150, "grab-real");
    h.layout(id, 200, 150, false);
    h.pump();
    focus_view(&mut h, id);
    let root_surface = h.state.views.get(id).unwrap().surface().unwrap();
    let serial = fresh_user_serial(&mut h);

    let (_popup_surface, _px, _popup) = make_mapped_popup(
        &mut h,
        &root_xdg,
        "grab-real-popup",
        Some(u32::from(serial)),
    );
    h.pump();

    assert!(!h.client.popup_done, "the grab was granted, not dismissed");
    let keyboard = h.state.seat.get_keyboard().expect("keyboard");
    assert!(keyboard.is_grabbed(), "the keyboard grab was installed");
    assert_ne!(
        keyboard_focus(&h),
        Some(root_surface),
        "the keyboard moved to the popup"
    );
    assert!(
        h.state.seat.get_pointer().expect("pointer").is_grabbed(),
        "the pointer grab was installed"
    );
}

/// Atomicity: when the pointer half of a grab must be refused (the pointer
/// is held by a click grab under a different serial), the keyboard half
/// must not be installed either. The old order installed the keyboard grab
/// and focus first, then refused — leaving both in place.
#[test]
fn a_refused_pointer_grab_leaves_no_keyboard_grab_behind() {
    let mut h = Harness::new("grab-atomic");
    let (id, _surface, root_xdg, _top, _buf) = h.create_and_map(200, 150, "grab-atomic");
    h.layout(id, 200, 150, false);
    h.pump();
    focus_view(&mut h, id);
    let root_surface = h.state.views.get(id).unwrap().surface().unwrap();

    // A press puts the pointer under a click grab with its own serial.
    h.state.inject_pointer(50.0, 50.0);
    h.state.inject_button(0x110, true);
    h.pump();
    assert!(
        h.state.seat.get_pointer().expect("pointer").is_grabbed(),
        "the click grab holds the pointer"
    );

    // A fresh, real serial — but not the click grab's.
    let serial = fresh_user_serial(&mut h);
    let (_popup_surface, _px, _popup) = make_mapped_popup(
        &mut h,
        &root_xdg,
        "grab-atomic-popup",
        Some(u32::from(serial)),
    );
    h.pump();

    assert!(h.client.popup_done, "the grab was refused and dismissed");
    let keyboard = h.state.seat.get_keyboard().expect("keyboard");
    assert!(
        !keyboard.is_grabbed(),
        "the refused grab left no keyboard grab installed"
    );
    assert_eq!(
        keyboard_focus(&h),
        Some(root_surface),
        "the keyboard focus was never stolen"
    );
}

/// A second `move` request carrying the active grab's serial must not
/// clear the drag the first one started: installing the replacement grab
/// runs the old grab's `unset`, which finishes whatever drag is current.
#[test]
fn a_duplicate_xdg_drag_request_keeps_the_drag() {
    let mut h = Harness::new("drag-duplicate");
    let (id, _surface, _root_xdg, toplevel, _buf) = h.create_and_map(200, 150, "drag-dup");
    h.layout(id, 200, 150, false);
    h.pump();
    focus_view(&mut h, id);

    h.state.inject_pointer(50.0, 50.0);
    h.state.inject_button(0x110, true);
    h.pump();
    let serial = u32::from(
        h.state
            .user_action_serials
            .last()
            .expect("the press was recorded")
            .0,
    );
    let seat = h.client.seat.as_ref().expect("seat").clone();

    // `resize` rather than `move`: the generated client names the latter
    // for a Rust keyword and offers no usable spelling.
    toplevel.resize(&seat, serial, xdg_toplevel::ResizeEdge::BottomRight);
    h.pump();
    assert!(
        h.state.pointer_drag.is_some(),
        "the first move request started the drag"
    );

    // `resize` rather than `move`: the generated client names the latter
    // for a Rust keyword and offers no usable spelling.
    toplevel.resize(&seat, serial, xdg_toplevel::ResizeEdge::BottomRight);
    h.pump();
    let drag = h.state.pointer_drag.as_ref().expect("the drag survives");
    assert!(drag.client_requested, "still the client's drag");
    assert_eq!(drag.id, id);
    assert!(
        h.client
            .last_toplevel_states
            .contains(&xdg_toplevel::State::Resizing),
        "the Resizing state the first request set was not unset by the second"
    );
}

/// Releasing a client-requested move ends the grab and returns: the release is
/// dispatched through `ClientDragGrab::button`, whose `unset` runs while
/// Smithay holds the pointer's grab lock. A re-hit-test inside it
/// (`refresh_pointer_focus` calls `PointerHandle::motion`, which locks the
/// same non-reentrant mutex) deadlocked the compositor main thread on the
/// button up of every `xdg_toplevel.move` / `_NET_WM_MOVERESIZE` drag.
///
/// The watchdog turns that hang into a test failure instead of wedging the
/// whole suite for ever; `#[should_panic]`-style timeouts do not exist here.
#[test]
fn releasing_a_client_requested_move_ends_the_grab_and_returns() {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if matches!(
            done_rx.recv_timeout(Duration::from_secs(30)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            eprintln!("deadlock: releasing a client-requested move never returned");
            std::process::abort();
        }
    });

    let mut h = Harness::new("drag-release-move");
    let (id, _surface, _root_xdg, toplevel, _buf) = h.create_and_map(200, 150, "drag-move");
    h.layout(id, 200, 150, false);
    h.pump();
    focus_view(&mut h, id);

    h.state.inject_pointer(50.0, 50.0);
    h.state.inject_button(0x110, true);
    h.pump();
    let serial = u32::from(
        h.state
            .user_action_serials
            .last()
            .expect("the press was recorded")
            .0,
    );
    let seat = h.client.seat.as_ref().expect("seat").clone();
    let root_surface = h.state.views.get(id).unwrap().surface().unwrap();

    // Interactive move, as a client's title bar asks for on press.
    toplevel._move(&seat, serial);
    h.pump();
    let drag = h
        .state
        .pointer_drag
        .as_ref()
        .expect("the move started a drag");
    assert!(drag.client_requested, "the client's own grab owns the drag");
    assert_eq!(drag.id, id);
    assert!(
        h.state.seat.get_pointer().expect("pointer").is_grabbed(),
        "the drag installed its pointer grab"
    );

    // The hand moves the pointer, then lets go.
    h.state.inject_pointer(120.0, 80.0);
    h.pump();
    h.state.inject_button(0x110, false);
    h.pump();

    assert!(
        h.state.pointer_drag.is_none(),
        "the button release finished the drag"
    );
    assert!(
        !h.state.seat.get_pointer().expect("pointer").is_grabbed(),
        "the client drag grab was unset"
    );
    assert!(
        !h.state.pointer_refresh_pending,
        "the deferred focus refresh ran"
    );
    assert_eq!(
        h.state.seat.get_pointer().expect("pointer").current_focus(),
        Some(root_surface),
        "the pointer is re-aimed at the window under it once the drag ends"
    );

    // Still answering: a further request is handled normally.
    h.state.inject_pointer(60.0, 60.0);
    h.pump();
    let _ = done_tx.send(());
}

/// Advertising the harness output the way the backends do, and returning
/// the proxy the client bound for it. Keeps the global alive in the
/// caller's binding for as long as it needs the proxy.
fn advertise_output(h: &mut Harness) -> wayland_client::protocol::wl_output::WlOutput {
    if h.client.output.is_none() {
        // The global stays advertised until the harness drops the display: a
        // `GlobalId` is just a handle for removing it later, not a guard, so
        // there is nothing to keep alive past this call.
        let _ = h
            ._output
            .create_global::<crate::state::ViewportState>(&h.state.display_handle);
        h.pump();
    }
    h.client.output.clone().expect("the harness output global")
}

fn lock_via_client(
    h: &mut Harness,
) -> wayland_protocols::ext::session_lock::v1::client::ext_session_lock_v1::ExtSessionLockV1 {
    let qh = h.queue.handle();
    let manager = h
        .client
        .session_lock_manager
        .as_ref()
        .expect("session lock manager")
        .clone();
    let lock = manager.lock(&qh, ());
    h.pump();
    assert!(h.client.session_locked, "the locker was confirmed");
    assert!(h.state.locked, "the compositor is locked");
    lock
}

fn commit_buffer(
    h: &mut Harness,
    surface: &wayland_client::protocol::wl_surface::WlSurface,
    width: i32,
    height: i32,
    tag: &str,
) {
    let qh = h.queue.handle();
    let shm = h.client.shm.as_ref().expect("shm").clone();
    let buffer = make_shm_buffer(&shm, &qh, width, height, tag);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    h.pump();
}

/// Locking takes the pointer as well as the keyboard, and unlocking puts
/// the pointer back on the window under it. Before the pointer refreshes
/// were added, the window kept its pointer focus (and any capture) behind
/// the lock screen, and kept the pre-lock focus after it.
#[test]
fn lock_takes_the_pointer_and_unlock_gives_it_back() {
    let mut h = Harness::new("lock-pointer");
    let (id, _surface, _xdg, _top, _buf) = h.create_and_map(200, 150, "lock-pointer");
    h.layout(id, 200, 150, false);
    h.pump();
    focus_view(&mut h, id);
    let root_surface = h.state.views.get(id).unwrap().surface().unwrap();

    h.state.inject_pointer(50.0, 50.0);
    h.pump();
    assert_eq!(
        h.state.seat.get_pointer().expect("pointer").current_focus(),
        Some(root_surface.clone()),
        "the pointer is over the window before the lock"
    );

    let output = advertise_output(&mut h);
    let lock = lock_via_client(&mut h);
    assert_eq!(
        keyboard_focus(&h),
        None,
        "the keyboard goes nowhere until a lock surface commits"
    );
    assert_eq!(
        h.state.seat.get_pointer().expect("pointer").current_focus(),
        None,
        "the lock took the pointer off the window"
    );

    // The lock surface commits and takes the keyboard.
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let lock_surface_wl = compositor.create_surface(&qh, ());
    let _lock_surface = lock.get_lock_surface(&lock_surface_wl, &output, &qh, ());
    h.pump();
    assert_eq!(
        h.client.lock_surface_configures,
        vec![(h.client.lock_surface_configures[0].0, 1920, 1080)],
        "the lock surface was sized to the whole output"
    );
    commit_buffer(&mut h, &lock_surface_wl, 1920, 1080, "lock-pointer-buffer");
    let server_lock_surface = h
        .state
        .lock_surfaces
        .get("UNIT-1")
        .expect("our lock surface")
        .wl_surface()
        .clone();
    assert_eq!(
        keyboard_focus(&h),
        Some(server_lock_surface),
        "the lock surface holds the keyboard while drawing"
    );

    lock.unlock_and_destroy();
    h.pump();
    assert!(!h.state.locked, "the session unlocked");
    assert_eq!(
        h.state.seat.get_pointer().expect("pointer").current_focus(),
        Some(root_surface),
        "unlock put the pointer back on the window under it"
    );
}

/// Two monitors, two lock surfaces committing in alternation: the second
/// surface's commit must not steal the keyboard from the first. Focus
/// moves between lock surfaces only when a key asks (`refocus_lock`).
#[test]
fn a_sibling_lock_surface_commit_does_not_steal_keyboard_focus() {
    let mut h = Harness::new("lock-two-monitors");
    let (id, _surface, _xdg, _top, _buf) = h.create_and_map(200, 150, "lock-two");
    h.layout(id, 200, 150, false);
    h.pump();

    let _first = advertise_output(&mut h);
    assert_eq!(h.client.outputs.len(), 1, "the harness output is bound");

    // A second head, advertised after the client connected, like a hotplug.
    let second = smithay::output::Output::new(
        "UNIT-2".to_owned(),
        smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: "Viewport".to_owned(),
            model: "Unit two".to_owned(),
            serial_number: String::new(),
        },
    );
    let mode = smithay::output::Mode {
        size: (1920, 1080).into(),
        refresh: 60_000,
    };
    second.change_current_state(
        Some(mode),
        Some(smithay::utils::Transform::Normal),
        None,
        Some((1920, 0).into()),
    );
    second.set_preferred(mode);
    h.state.map_output_at(&second, (1920, 0));
    let _second_global =
        second.create_global::<crate::state::ViewportState>(&h.state.display_handle);
    h.pump();
    assert_eq!(h.client.outputs.len(), 2, "the second output was bound");
    let (output_a, output_b) = (h.client.outputs[0].clone(), h.client.outputs[1].clone());

    let lock = lock_via_client(&mut h);
    let qh = h.queue.handle();
    let compositor = h.client.compositor.as_ref().expect("compositor").clone();
    let surface_a = compositor.create_surface(&qh, ());
    let _lock_a = lock.get_lock_surface(&surface_a, &output_a, &qh, ());
    let surface_b = compositor.create_surface(&qh, ());
    let _lock_b = lock.get_lock_surface(&surface_b, &output_b, &qh, ());
    h.pump();

    let server_a = h
        .state
        .lock_surfaces
        .get("UNIT-1")
        .expect("lock A")
        .wl_surface()
        .clone();
    let server_b = h
        .state
        .lock_surfaces
        .get("UNIT-2")
        .expect("lock B")
        .wl_surface()
        .clone();

    // B commits first and takes the keyboard; A committing afterwards (its
    // own frame cadence) must leave it there.
    commit_buffer(&mut h, &surface_b, 1920, 1080, "lock-two-b");
    assert_eq!(keyboard_focus(&h), Some(server_b.clone()));
    commit_buffer(&mut h, &surface_a, 1920, 1080, "lock-two-a");
    assert_eq!(
        keyboard_focus(&h),
        Some(server_b),
        "a sibling lock surface's commit did not steal the keyboard"
    );
    let _ = server_a;
}
