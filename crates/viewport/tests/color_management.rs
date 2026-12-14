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
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_compositor, wl_registry, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1,
    wp_color_manager_v1::{
        self, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1,
    },
    wp_image_description_creator_params_v1, wp_image_description_v1,
    wp_image_description_v1::WpImageDescriptionV1,
};

/// Which description a creation request asked for, carried as the object's
/// user data so a `ready` or `failed` can be filed under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Made {
    Scrgb,
    Bt2100,
    Parametric,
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

/// A connection to the compositor under test, with the globals bound.
fn attach(compositor: &Compositor) -> (Connection, EventQueue<Client>, Client) {
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a Wayland display");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let connection = Connection::from_socket(
        UnixStream::connect(PathBuf::from(runtime).join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection");
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut client = Client::default();
    queue.roundtrip(&mut client).expect("globals");
    (connection, queue, client)
}

/// Roundtrip until the compositor has said `done`, within a few seconds.
fn settle(queue: &mut EventQueue<Client>, client: &mut Client) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while (!client.done || client.manager.is_none()) && Instant::now() < deadline {
        queue.roundtrip(client).expect("the advertisement");
    }
}

fn main() {
    let compositor = Compositor::builder("color-management")
        .prefix("viewport-color-management")
        .no_shell()
        .start();
    let (connection, mut queue, mut client) = attach(&compositor);
    settle(&mut queue, &mut client);
    assert!(
        client.manager.is_some(),
        "wp_color_manager_v1 was never offered:\n{}",
        compositor.log()
    );

    color_management_advertises_only_what_it_honours(&client);
    color_management_wine_descriptions_arrive_ready(&mut queue, &mut client);
    color_management_parametric_fallback_still_works(&mut queue, &mut client);
    color_management_set_primaries_is_refused(&mut queue, &mut client, &connection);
}

/// The advertisement, as a client sees it.
///
/// `set_primaries` is the one that must not be here: the handler refuses it,
/// and a feature bit a client acts on is a promise that the connection will
/// survive the request. The two Windows descriptions are the ones Wine acts
/// on, and they stay.
fn color_management_advertises_only_what_it_honours(client: &Client) {
    let features = &client.features;
    for expected in [
        Feature::Parametric,
        Feature::SetLuminances,
        Feature::WindowsScrgb,
        Feature::WindowsBt2100,
    ] {
        assert!(
            features.contains(&expected),
            "{expected:?} is not advertised; features are {features:?}"
        );
    }
    for refused in [Feature::SetPrimaries, Feature::SetTfPower, Feature::IccV2V4] {
        assert!(
            !features.contains(&refused),
            "{refused:?} is advertised but the creator-params handler refuses it; \
             features are {features:?}"
        );
    }
    assert!(
        client.intents.contains(&RenderIntent::Perceptual),
        "the protocol requires the perceptual intent"
    );
    assert!(
        client
            .transfer_functions
            .contains(&TransferFunction::St2084Pq),
        "PQ has to be offered for an HDR description to be creatable"
    );
    assert!(
        client.primaries.contains(&Primaries::Bt2020),
        "BT.2020 has to be offered for an HDR description to be creatable"
    );
}

/// `create_windows_scrgb` and `create_windows_bt2100`, the two calls
/// `winewayland.drv` makes from `color_manager_supported_feature`.
fn color_management_wine_descriptions_arrive_ready(
    queue: &mut EventQueue<Client>,
    client: &mut Client,
) {
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();

    let _scrgb = manager.create_windows_scrgb(&qh, Made::Scrgb);
    let bt2100 = manager.create_windows_bt2100(&qh, Made::Bt2100);
    let deadline = Instant::now() + Duration::from_secs(10);
    while (client.identity(Made::Scrgb).is_none() || client.identity(Made::Bt2100).is_none())
        && Instant::now() < deadline
    {
        queue.roundtrip(client).expect("the descriptions");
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
         answer Wine reads: {:?}",
        client.ready
    );
    assert!(
        client.identity(Made::Bt2100).is_some_and(|id| id != 0),
        "the BT.2100 description never became ready — this is what an HDR10 swapchain is \
         presented with: {:?}",
        client.ready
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
    queue.roundtrip(client).expect("set_image_description");
    assert!(
        client.failed.is_empty(),
        "the compositor refused the description Wine sets on an HDR surface: {:?}",
        client.failed
    );
}

/// The path a client that cannot set custom chromaticities still has: named
/// primaries, a named curve and explicit luminances.
fn color_management_parametric_fallback_still_works(
    queue: &mut EventQueue<Client>,
    client: &mut Client,
) {
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();

    let creator = manager.create_parametric_creator(&qh, ());
    creator.set_tf_named(TransferFunction::St2084Pq);
    creator.set_primaries_named(Primaries::Bt2020);
    creator.set_luminances(2_000, 10_000, 203);
    let _description = creator.create(&qh, Made::Parametric);

    let deadline = Instant::now() + Duration::from_secs(10);
    while client.identity(Made::Parametric).is_none() && Instant::now() < deadline {
        queue.roundtrip(client).expect("the parametric description");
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
        "a description from named primaries, a named curve and luminances never became ready"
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
) {
    let manager = client.manager.clone().expect("the manager");
    let qh = queue.handle();
    let creator = manager.create_parametric_creator(&qh, ());
    // BT.2020's chromaticities, the ones the HDR path would otherwise bake.
    creator.set_primaries(
        708_000, 292_000, 170_000, 797_000, 131_000, 46_000, 312_700, 329_000,
    );

    let outcome = queue.roundtrip(client);
    let Some(refused) = connection.protocol_error() else {
        panic!("set_primaries was accepted: roundtrip gave {outcome:?}, and the connection carried no protocol error");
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
