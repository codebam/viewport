// SPDX-License-Identifier: GPL-3.0-or-later
//
// What wp_color_representation_v1 promises a video client, from the client's
// side: attach an RGB buffer, commit, then say what its pixels mean and commit
// again. The second commit carries no buffer — the surface's contents are the
// ones the first commit made — and the protocol's check is about "the
// committed surface contents ... if contents exist", so a Y′CbCr declaration
// over those RGB contents has to raise `pixel_format`.
//
// The check used to read only the buffer the *declaring* commit attached,
// which is none: `SurfaceAttributes::current().buffer` in a post-commit hook
// holds what that commit carried, and Smithay's buffer handler consumes it
// straight afterwards. The declaration then landed on the surface with nothing
// said to anybody, and the renderer applied a Y′CbCr conversion to RGB pixels.
//
// This is the one sequence a real client uses, so it is the one the suite
// drives: a real wl_shm buffer, a real compositor, and the protocol error read
// back off the connection.

mod common;

use common::Compositor;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::wp::color_representation::v1::client::{
    wp_color_representation_manager_v1::{self, WpColorRepresentationManagerV1},
    wp_color_representation_surface_v1::{self, Coefficients, Range},
};

/// The globals this suite binds, and the advertisement it reads off them.
#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    manager: Option<WpColorRepresentationManagerV1>,
    /// The coefficients-and-range pairs the compositor offers.
    pairs: Vec<(Coefficients, Range)>,
    /// The advertisement is finished.
    done: bool,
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
            "wl_shm" => {
                state.shm = Some(registry.bind(name, version.min(1), qh, ()));
            }
            "wp_color_representation_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<WpColorRepresentationManagerV1, ()> for Client {
    fn event(
        state: &mut Self,
        _: &WpColorRepresentationManagerV1,
        event: wp_color_representation_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_color_representation_manager_v1::Event::SupportedCoefficientsAndRanges {
                coefficients,
                range,
            } => {
                // A value this client's version does not name is not an
                // answer to anything here, so it is dropped rather than
                // guessed at.
                if let (Ok(coefficients), Ok(range)) =
                    (coefficients.into_result(), range.into_result())
                {
                    state.pairs.push((coefficients, range));
                }
            }
            wp_color_representation_manager_v1::Event::Done => state.done = true,
            _ => {}
        }
    }
}

// The surface object only carries requests here: nothing to dispatch.
delegate_noop!(Client: ignore wp_color_representation_surface_v1::WpColorRepresentationSurfaceV1);
delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);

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

/// An RGB buffer the compositor will accept, over shared memory.
///
/// shm is RGB by definition, which is the whole point: the declaration below
/// is about Y′CbCr, and the contents it is committed against are not.
fn rgb_buffer(shm: &wl_shm::WlShm, qh: &QueueHandle<Client>) -> (wl_buffer::WlBuffer, OwnedFd) {
    const WIDTH: i32 = 16;
    const HEIGHT: i32 = 16;
    let stride = WIDTH as usize * 4;
    let size = stride * HEIGHT as usize;

    let name = b"color-representation\0";
    let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, 0) };
    assert!(fd >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    assert_eq!(
        unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) },
        0
    );

    let pool = shm.create_pool(
        unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
        size as i32,
        qh,
        (),
    );
    let buffer = pool.create_buffer(
        0,
        WIDTH,
        HEIGHT,
        stride as i32,
        wl_shm::Format::Xrgb8888,
        qh,
        (),
    );
    pool.destroy();
    (buffer, fd)
}

fn main() {
    let compositor = Compositor::builder("color-representation")
        .prefix("viewport-color-representation")
        .no_shell()
        .start();
    let (connection, mut queue, mut client) = attach(&compositor);
    settle(&mut queue, &mut client);
    assert!(
        client.manager.is_some(),
        "wp_color_representation_manager_v1 was never offered:\n{}",
        compositor.log()
    );

    color_representation_advertises_what_the_sampler_takes(&client);
    color_representation_refuses_ycbcr_over_rgb_contents(&mut queue, &mut client, &connection);
}

/// The advertisement: every pair has to be one the Vulkan sampler can be told,
/// and identity — the only one that names no conversion — is not offered.
fn color_representation_advertises_what_the_sampler_takes(client: &Client) {
    for coefficients in [
        Coefficients::Bt709,
        Coefficients::Bt601,
        Coefficients::Bt2020,
    ] {
        assert!(
            client.pairs.iter().any(|(held, _)| *held == coefficients),
            "{coefficients:?} is not advertised; pairs are {:?}",
            client.pairs
        );
    }
    assert!(
        !client
            .pairs
            .iter()
            .any(|(coefficients, _)| *coefficients == Coefficients::Identity),
        "identity names no conversion and must not be offered: {:?}",
        client.pairs
    );
}

/// The check the protocol puts on every commit, on a commit that attached no
/// buffer. It has to be the last thing this client does: the error ends the
/// connection.
fn color_representation_refuses_ycbcr_over_rgb_contents(
    queue: &mut EventQueue<Client>,
    client: &mut Client,
    connection: &Connection,
) {
    let qh = queue.handle();
    let surface = client
        .compositor
        .as_ref()
        .expect("wl_compositor")
        .create_surface(&qh, ());
    let object = client
        .manager
        .as_ref()
        .expect("the manager")
        .get_surface(&surface, &qh, ());
    let (buffer, _fd) = rgb_buffer(client.shm.as_ref().expect("wl_shm"), &qh);

    // The contents first: attach, commit, and let the compositor see it.
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    queue.roundtrip(client).expect("the attach");

    // Then the declaration, on a commit that attaches nothing. The surface's
    // contents are still the RGB buffer above, so this is the contradiction
    // the protocol's `pixel_format` error exists for.
    object.set_coefficients_and_range(Coefficients::Bt709, Range::Limited);
    surface.commit();

    let outcome = queue.roundtrip(client);
    let Some(refused) = connection.protocol_error() else {
        panic!(
            "a Y'CbCr declaration over an RGB buffer was accepted: the roundtrip gave \
             {outcome:?} and the connection carried no protocol error"
        );
    };
    // `pixel_format` is 3 in `wp_color_representation_surface_v1`'s error enum,
    // and the error belongs on the object that made the declaration.
    assert_eq!(
        refused.code, 3,
        "expected pixel_format (3), got {refused:?}"
    );
    assert!(
        refused
            .object_interface
            .contains("wp_color_representation_surface_v1"),
        "the error has to name the object that made the declaration, got {refused:?}"
    );
}
