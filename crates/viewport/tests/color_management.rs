// SPDX-License-Identifier: GPL-3.0-or-later
//
// What Wine and Proton actually ask wp_color_manager_v1 for.
//
// `color_management.rs` dropped `Feature::SetPrimaries` from the
// advertisement because nothing implements `set_primaries`: the creator-params
// handler answers it with `UnsupportedFeature`, which kills the client's
// connection, and a feature bit is a promise that the request behind it works.
// The question that decision turns on is whether the clients that read this
// global — Wine, and Proton on top of it — need that bit to reach HDR.
//
// They do not, and this is the part of that answer a test can hold: the two
// descriptions Wine creates are `create_windows_scrgb` and
// `create_windows_bt2100` (`dlls/winewayland.drv/wayland_surface.c`,
// `color_manager_supported_feature`), and both still arrive ready with the
// bit gone. Wine never creates a parametric description at all, so the
// parametric path below is the fallback a client that does have to describe
// its buffers by name still has: named primaries, named transfer function,
// luminances — and it works.
//
// The refusal itself is checked too. Keeping the reply while dropping the
// advertisement is the deliberate half of the change: a client that calls
// `set_primaries` anyway is told, on the object that made the request, that
// the feature is unsupported.

mod common;

use common::Compositor;
use std::fmt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_compositor, wl_registry, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, DispatchError, EventQueue, QueueHandle};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1,
    wp_color_manager_v1::{
        self, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1,
    },
    wp_image_description_creator_params_v1, wp_image_description_info_v1, wp_image_description_v1,
    wp_image_description_v1::WpImageDescriptionV1,
};

/// How long a reply from the compositor is waited for.
///
/// The same discipline as `common/mod.rs`'s `PATIENCE`: long enough for a
/// loaded CI runner still to make it, short enough that a reply that never
/// comes fails inside the test instead of hanging the suite. Every roundtrip
/// below is bounded by this deadline; none calls `EventQueue::roundtrip`, whose
/// `poll(2)` has no timeout and so can block past any deadline around it.
const PATIENCE: Duration = Duration::from_secs(10);

/// Which description a creation request asked for, carried as the object's
/// user data so a `ready` or `failed` can be filed under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Made {
    Scrgb,
    Bt2100,
    Parametric,
    Hlg,
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    manager: Option<WpColorManagerV1>,
    intents: Vec<RenderIntent>,
    features: Vec<Feature>,
    transfer_functions: Vec<TransferFunction>,
    primaries: Vec<Primaries>,
    /// The advertisement is finished: the manager has sent `done`.
    done: bool,
    /// Identity per description that arrived ready, in arrival order.
    ready: Vec<(Made, u64)>,
    /// The reason per description that failed, in arrival order.
    failed: Vec<(Made, String)>,
    /// What an image description's `get_information` object said about the
    /// primary volume: minimum, maximum, reference white.
    info_luminances: Option<(u32, u32, u32)>,
    /// And the range it said the description targets: minimum, maximum.
    info_target: Option<(u32, u32)>,
    /// The info object's `done`, which means it has said everything.
    info_done: bool,
}

impl Client {
    fn identity(&self, made: Made) -> Option<u64> {
        self.ready
            .iter()
            .find(|(which, _)| *which == made)
            .map(|(_, identity)| *identity)
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" => {
                state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
            }
            // Three is what this compositor implements, and the version
            // `create_windows_bt2100` needs.
            "wp_color_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for Client {
    fn event(
        state: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // The events carry a `WEnum`, which holds the number the
            // compositor sent: a value this client's protocol version does
            // not name is not an answer to anything here, so it is dropped
            // rather than guessed at.
            wp_color_manager_v1::Event::SupportedIntent { render_intent } => {
                if let Ok(intent) = render_intent.into_result() {
                    state.intents.push(intent);
                }
            }
            wp_color_manager_v1::Event::SupportedFeature { feature } => {
                if let Ok(feature) = feature.into_result() {
                    state.features.push(feature);
                }
            }
            wp_color_manager_v1::Event::SupportedTfNamed { tf } => {
                if let Ok(tf) = tf.into_result() {
                    state.transfer_functions.push(tf);
                }
            }
            wp_color_manager_v1::Event::SupportedPrimariesNamed { primaries } => {
                if let Ok(primaries) = primaries.into_result() {
                    state.primaries.push(primaries);
                }
            }
            wp_color_manager_v1::Event::Done => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, Made> for Client {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        made: &Made,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Ready { identity } => {
                state.ready.push((*made, identity as u64));
            }
            wp_image_description_v1::Event::Ready2 {
                identity_hi,
                identity_lo,
            } => {
                state
                    .ready
                    .push((*made, ((identity_hi as u64) << 32) | identity_lo as u64));
            }
            wp_image_description_v1::Event::Failed { msg, .. } => {
                state.failed.push((*made, msg));
            }
            _ => {}
        }
    }
}

// Both of these only carry requests here: the creator takes parameters and
// creates; the surface object takes the description. Nothing to dispatch.
delegate_noop!(Client: ignore wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1);
delegate_noop!(Client: ignore wp_color_management_surface_v1::WpColorManagementSurfaceV1);
delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_surface::WlSurface);

// The callback a `wl_display.sync` roundtrip creates: its `done` is the
// server's promise that every request before the sync has been answered.
impl Dispatch<wl_callback::WlCallback, Arc<AtomicBool>> for Client {
    fn event(
        _state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        done: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            done.store(true, Ordering::Relaxed);
        }
    }
}

impl Dispatch<wp_image_description_info_v1::WpImageDescriptionInfoV1, ()> for Client {
    fn event(
        state: &mut Self,
        _: &wp_image_description_info_v1::WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_info_v1::Event::Luminances {
                min_lum,
                max_lum,
                reference_lum,
            } => state.info_luminances = Some((min_lum, max_lum, reference_lum)),
            wp_image_description_info_v1::Event::TargetLuminance { min_lum, max_lum } => {
                state.info_target = Some((min_lum, max_lum));
            }
            wp_image_description_info_v1::Event::Done => state.info_done = true,
            _ => {}
        }
    }
}

/// Why a bounded roundtrip stopped before its sync callback's `done`.
#[derive(Debug)]
enum RoundtripError {
    /// The deadline passed while the compositor was still not answering.
    Timeout,
    /// Reading or flushing the Wayland connection failed.
    Wayland(WaylandError),
    /// The event queue rejected an event (including a protocol error).
    Dispatch(DispatchError),
}

impl fmt::Display for RoundtripError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "the compositor did not answer before the deadline"),
            Self::Wayland(err) => write!(f, "the Wayland connection failed: {err:?}"),
            Self::Dispatch(err) => write!(f, "dispatching the Wayland events failed: {err}"),
        }
    }
}

/// One non-blocking read and dispatch pass.
///
/// `prepare_read` and `dispatch_pending` never wait: the Rust Wayland backend
/// reads with `MSG_DONTWAIT` and reports `WouldBlock` when nothing is ready,
/// so a compositor that has stopped answering cannot stall this call — unlike
/// `EventQueue::roundtrip`, which blocks in `poll(2)` with no timeout.
fn pump(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
) -> Result<(), RoundtripError> {
    connection.flush().map_err(RoundtripError::Wayland)?;
    if let Some(guard) = connection.prepare_read() {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(RoundtripError::Wayland(err)),
        }
    }
    queue
        .dispatch_pending(client)
        .map_err(RoundtripError::Dispatch)?;
    Ok(())
}

/// A `wl_display.sync` roundtrip whose wait never passes `deadline`.
///
/// The sync callback's `done` is the same promise `roundtrip` waits for:
/// every request before the sync has been answered. Here every read is
/// non-blocking and checked against the deadline, so a compositor that never
/// replies fails the wait instead of hanging the suite.
fn roundtrip_until(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    deadline: Instant,
) -> Result<(), RoundtripError> {
    let done = Arc::new(AtomicBool::new(false));
    let qh = queue.handle();
    let _callback = connection.display().sync(&qh, done.clone());
    loop {
        pump(connection, queue, client)?;
        if done.load(Ordering::Relaxed) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(RoundtripError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Wait for one roundtrip, panicking with what was awaited and the
/// compositor's log when the deadline passes or the connection fails.
fn expect_roundtrip(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    compositor: &Compositor,
    what: &str,
) {
    let deadline = Instant::now() + PATIENCE;
    if let Err(err) = roundtrip_until(connection, queue, client, deadline) {
        panic!(
            "{what} did not arrive within {PATIENCE:?}: {err}\n{}",
            compositor.log()
        );
    }
}

/// A connection to the compositor under test, with the globals bound.
fn attach(compositor: &Compositor) -> (Connection, EventQueue<Client>, Client) {
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a Wayland display");
    let connection = Connection::from_socket(
        UnixStream::connect(compositor.runtime_dir().join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection");
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut client = Client::default();
    expect_roundtrip(
        &connection,
        &mut queue,
        &mut client,
        compositor,
        "the Wayland globals",
    );
    (connection, queue, client)
}

/// Roundtrip until the compositor has said `done`, within [`PATIENCE`].
fn settle(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    compositor: &Compositor,
) {
    let deadline = Instant::now() + PATIENCE;
    while (!client.done || client.manager.is_none()) && Instant::now() < deadline {
        if let Err(err) = roundtrip_until(connection, queue, client, deadline) {
            panic!(
                "the color manager advertisement did not finish within {PATIENCE:?}: {err}\n{}",
                compositor.log()
            );
        }
    }
}

fn main() {
    let compositor = Compositor::builder("color-management")
        .prefix("viewport-color-management")
        .no_shell()
        .start();
    let (connection, mut queue, mut client) = attach(&compositor);
    settle(&connection, &mut queue, &mut client, &compositor);
    assert!(
        client.manager.is_some(),
        "wp_color_manager_v1 was never offered:\n{}",
        compositor.log()
    );

    color_management_advertises_only_what_it_honours(&client, &compositor);
    color_management_wine_descriptions_arrive_ready(
        &connection,
        &mut queue,
        &mut client,
        &compositor,
    );
    let hlg = color_management_parametric_fallback_still_works(
        &connection,
        &mut queue,
        &mut client,
        &compositor,
    );
    color_management_information_arrives_with_the_roundtrip(
        &connection,
        &mut queue,
        &mut client,
        &compositor,
        &hlg,
    );
    color_management_set_luminances_rejects_a_reference_below_the_minimum(&compositor);
    color_management_mastering_metadata_is_refused(&compositor);
    color_management_set_primaries_is_refused(&mut queue, &mut client, &connection, &compositor);
}

/// The advertisement, as a client sees it.
///
/// `set_primaries` is the one that must not be here: the handler refuses it,
/// and a feature bit a client acts on is a promise that the connection will
/// survive the request. The two Windows descriptions are the ones Wine acts
/// on, and they stay.
fn color_management_advertises_only_what_it_honours(client: &Client, compositor: &Compositor) {
    let features = &client.features;
    for expected in [
        Feature::Parametric,
        Feature::SetLuminances,
        Feature::WindowsScrgb,
        Feature::WindowsBt2100,
    ] {
        assert!(
            features.contains(&expected),
            "{expected:?} is not advertised; features are {features:?}\n{}",
            compositor.log()
        );
    }
    for refused in [Feature::SetPrimaries, Feature::SetTfPower, Feature::IccV2V4] {
        assert!(
            !features.contains(&refused),
            "{refused:?} is advertised but the creator-params handler refuses it; \
             features are {features:?}\n{}",
            compositor.log()
        );
    }
    assert!(
        client.intents.contains(&RenderIntent::Perceptual),
        "the protocol requires the perceptual intent\n{}",
        compositor.log()
    );
    assert!(
        client
            .transfer_functions
            .contains(&TransferFunction::St2084Pq),
        "PQ has to be offered for an HDR description to be creatable\n{}",
        compositor.log()
    );
    assert!(
        client.primaries.contains(&Primaries::Bt2020),
        "BT.2020 has to be offered for an HDR description to be creatable\n{}",
        compositor.log()
    );
}

/// `create_windows_scrgb` and `create_windows_bt2100`, the two calls
/// `winewayland.drv` makes from `color_manager_supported_feature`.
fn color_management_wine_descriptions_arrive_ready(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    compositor: &Compositor,
) {
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();

    let _scrgb = manager.create_windows_scrgb(&qh, Made::Scrgb);
    let bt2100 = manager.create_windows_bt2100(&qh, Made::Bt2100);
    let deadline = Instant::now() + PATIENCE;
    while (client.identity(Made::Scrgb).is_none() || client.identity(Made::Bt2100).is_none())
        && Instant::now() < deadline
    {
        if let Err(err) = roundtrip_until(connection, queue, client, deadline) {
            panic!(
                "the Windows descriptions did not arrive within {PATIENCE:?}: {err}\n{}",
                compositor.log()
            );
        }
    }
    assert_eq!(
        client.failed,
        Vec::new(),
        "a Windows description failed: {:?}",
        client.failed
    );
    assert!(
        client.identity(Made::Scrgb).is_some_and(|id| id != 0),
        "the scRGB description never became ready — this is the \"can this display do HDR\" \
         answer Wine reads: {:?}\n{}",
        client.ready,
        compositor.log()
    );
    assert!(
        client.identity(Made::Bt2100).is_some_and(|id| id != 0),
        "the BT.2100 description never became ready — this is what an HDR10 swapchain is \
         presented with: {:?}\n{}",
        client.ready,
        compositor.log()
    );

    // And the description the HDR path hands a surface, through the surface
    // object Wine creates for it. A surface with no buffer is enough: the
    // point is that the description is accepted, not that it is drawn.
    let surface = client
        .compositor
        .as_ref()
        .expect("wl_compositor")
        .create_surface(&qh, ());
    let cm_surface = manager.get_surface(&surface, &qh, ());
    cm_surface.set_image_description(&bt2100, RenderIntent::Perceptual);
    surface.commit();
    expect_roundtrip(
        connection,
        queue,
        client,
        compositor,
        "set_image_description",
    );
    assert!(
        client.failed.is_empty(),
        "the compositor refused the description Wine sets on an HDR surface: {:?}\n{}",
        client.failed,
        compositor.log()
    );
}

/// The path a client that cannot set custom chromaticities still has: named
/// primaries, a named curve and explicit luminances.
///
/// Two descriptions, because the two things a description can say about its
/// luminance range are different questions: PQ is absolute and its maximum is
/// fixed by the encoding, while HLG is relative and its maximum is whatever
/// the volume reaches — the case where reference white and maximum are not the
/// same number. The HLG description is handed back for the information check.
fn color_management_parametric_fallback_still_works(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    compositor: &Compositor,
) -> WpImageDescriptionV1 {
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();

    let creator = manager.create_parametric_creator(&qh, ());
    creator.set_tf_named(TransferFunction::St2084Pq);
    creator.set_primaries_named(Primaries::Bt2020);
    creator.set_luminances(2_000, 10_000, 203);
    let _description = creator.create(&qh, Made::Parametric);

    // HLG's stated volume: a minimum of 0.005 cd/m² in the wire's
    // ten-thousandths, a maximum of 1000, and reference white at 203. The
    // maximum is four times reference white, which is the headroom the
    // description has to report or a client concludes the screen cannot show
    // the stream.
    let hlg_creator = manager.create_parametric_creator(&qh, ());
    hlg_creator.set_tf_named(TransferFunction::Hlg);
    hlg_creator.set_primaries_named(Primaries::Bt2020);
    hlg_creator.set_luminances(50, 1_000, 203);
    let hlg = hlg_creator.create(&qh, Made::Hlg);

    let deadline = Instant::now() + PATIENCE;
    while (client.identity(Made::Parametric).is_none() || client.identity(Made::Hlg).is_none())
        && Instant::now() < deadline
    {
        if let Err(err) = roundtrip_until(connection, queue, client, deadline) {
            panic!(
                "the parametric descriptions did not arrive within {PATIENCE:?}: {err}\n{}",
                compositor.log()
            );
        }
    }
    assert_eq!(
        client.failed,
        Vec::new(),
        "the parametric path failed, and that is the fallback a client has instead of \
         set_primaries: {:?}",
        client.failed
    );
    assert!(
        client.identity(Made::Parametric).is_some(),
        "a description from named primaries, a named curve and luminances never became ready\n{}",
        compositor.log()
    );
    assert!(
        client.identity(Made::Hlg).is_some(),
        "an HLG description never became ready: {:?}\n{}",
        client.ready,
        compositor.log()
    );
    hlg
}

/// `get_information`, and the ordering a `wl_display.sync` promises.
///
/// The compositor answers the request inside the same dispatch, so the events
/// are on the wire before the sync's own `done`. The second half of this check
/// is what the request is for: the luminances the client stated are the ones
/// the description reports, including an HLG maximum above reference white.
fn color_management_information_arrives_with_the_roundtrip(
    connection: &Connection,
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    compositor: &Compositor,
    description: &WpImageDescriptionV1,
) {
    let qh = queue.handle();
    let info = description.get_information(&qh, ());

    // One roundtrip: the sync is flushed after the request above, and a sync
    // is a promise that every request before it has been answered. The data
    // events have to be here when it returns — the info object's own `done` is
    // a destructor and the compositor sends it from an idle, which is the one
    // event this cannot check.
    expect_roundtrip(
        connection,
        queue,
        client,
        compositor,
        "the image description information",
    );

    let (min_lum, max_lum, reference_lum) = client.info_luminances.unwrap_or_else(|| {
        panic!(
            "the information object said nothing about the primary volume before the roundtrip \
             finished: its events arrived after the sync\n{}",
            compositor.log()
        )
    });
    // 0.005 cd/m² in ten-thousandths, the maximum as stated, and 203.
    assert_eq!(
        min_lum, 50,
        "the stated minimum did not survive to the wire"
    );
    assert_eq!(
        max_lum, 1_000,
        "an HLG description's maximum is the volume the client named, not reference white"
    );
    assert_eq!(reference_lum, 203);

    let (target_min, target_max) = client.info_target.unwrap_or_else(|| {
        panic!(
            "the information object never sent target_luminance\n{}",
            compositor.log()
        )
    });
    assert_eq!(target_min, min_lum);
    assert!(
        target_max > reference_lum,
        "an HLG description reporting a target maximum of {target_max} against a reference \
         white of {reference_lum} tells a client there is no headroom"
    );

    // The terminator is deferred, so it is not asserted here; drop the proxy
    // and let the compositor finish with it.
    drop(info);
}

/// The protocol's own constraint on `set_luminances`, and the end of a
/// connection that breaks it.
///
/// This needs its own connection: the protocol error closes it.
fn color_management_set_luminances_rejects_a_reference_below_the_minimum(compositor: &Compositor) {
    let (connection, mut queue, mut client) = attach(compositor);
    settle(&connection, &mut queue, &mut client, compositor);
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();

    let creator = manager.create_parametric_creator(&qh, ());
    creator.set_tf_named(TransferFunction::Hlg);
    creator.set_primaries_named(Primaries::Bt2020);
    // A minimum of 0.2 cd/m², a maximum of 1000, and a reference white of no
    // light at all — "less than or equal to 'min_lum'", which the protocol
    // makes `invalid_luminance`. The old check only compared the reference
    // white against the maximum, so this was accepted and described a
    // reference white of 0 cd/m².
    creator.set_luminances(2_000, 1_000, 0);

    let outcome = roundtrip_until(
        &connection,
        &mut queue,
        &mut client,
        Instant::now() + PATIENCE,
    );
    let Some(refused) = connection.protocol_error() else {
        panic!(
            "set_luminances accepted a reference white below the minimum: the roundtrip gave \
             {outcome:?} and the connection carried no protocol error\n{}",
            compositor.log()
        );
    };
    // `invalid_luminance` is 5 in `wp_image_description_creator_params_v1`.
    assert_eq!(
        refused.code, 5,
        "expected the creator's invalid_luminance (5), got {refused:?}"
    );
    assert!(
        refused
            .object_interface
            .contains("wp_image_description_creator_params_v1"),
        "the error has to name the creator that made the request, got {refused:?}"
    );
}

/// Mastering metadata is not advertised, so it is refused rather than accepted
/// as a no-op.
///
/// `feature.set_mastering_display_primaries` is not offered — honouring it
/// means tone mapping, which this renderer does not do — and the protocol says
/// a request behind an unadvertised feature raises `unsupported_feature`.
/// Accepting it silently told a client its mastering volume was in effect.
fn color_management_mastering_metadata_is_refused(compositor: &Compositor) {
    let (connection, mut queue, mut client) = attach(compositor);
    settle(&connection, &mut queue, &mut client, compositor);
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();

    let creator = manager.create_parametric_creator(&qh, ());
    creator.set_mastering_luminance(50, 1_000);

    let outcome = roundtrip_until(
        &connection,
        &mut queue,
        &mut client,
        Instant::now() + PATIENCE,
    );
    let Some(refused) = connection.protocol_error() else {
        panic!(
            "set_mastering_luminance was accepted although the feature is not advertised: \
             the roundtrip gave {outcome:?} and the connection carried no protocol error\n{}",
            compositor.log()
        );
    };
    // `unsupported_feature` is 2 in `wp_image_description_creator_params_v1`.
    assert_eq!(
        refused.code, 2,
        "expected the creator's unsupported_feature (2), got {refused:?}"
    );
    assert!(
        refused
            .object_interface
            .contains("wp_image_description_creator_params_v1"),
        "the error has to name the creator that made the request, got {refused:?}"
    );
}

/// The reply that replaced the advertisement.
///
/// Dropping the feature bit makes a compliant client stop asking; this checks
/// that a client that asks anyway is told why rather than being quietly given
/// a description with the wrong primaries. It has to be the last test: the
/// error ends the connection.
fn color_management_set_primaries_is_refused(
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    connection: &Connection,
    compositor: &Compositor,
) {
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();
    let creator = manager.create_parametric_creator(&qh, ());
    // BT.2020's chromaticities, the ones the HDR path would otherwise bake.
    creator.set_primaries(
        708_000, 292_000, 170_000, 797_000, 131_000, 46_000, 312_700, 329_000,
    );

    let outcome = roundtrip_until(connection, queue, client, Instant::now() + PATIENCE);
    let Some(refused) = connection.protocol_error() else {
        panic!(
            "set_primaries was accepted: roundtrip gave {outcome:?}, and the connection carried \
             no protocol error\n{}",
            compositor.log()
        );
    };
    // The code belongs to the error enum of the object the error was posted
    // on, and that is the creator, not the manager: in
    // `wp_image_description_creator_params_v1` `unsupported_feature` is 2.
    // (The manager's enum numbers it 0, which is the code a test that reads
    // the wrong interface would expect.)
    assert_eq!(
        refused.code, 2,
        "expected the creator's unsupported_feature (2), got {refused:?}"
    );
    assert!(
        refused
            .object_interface
            .contains("wp_image_description_creator_params_v1"),
        "the error has to name the creator that made the request, got {refused:?}"
    );
}
