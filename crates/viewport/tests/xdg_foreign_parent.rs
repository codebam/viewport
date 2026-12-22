// SPDX-License-Identifier: GPL-3.0-or-later
//
// A dialog one client opens for another reports its parent to the shell.
//
// `view.added` carries the parent for a window that already knows it when it
// maps. A file chooser is the other case: the dialog is the portal's window,
// in another process, and the parent is attached after it maps, over
// xdg-foreign-v2 — the asking client exports its surface, the dialog's client
// imports the handle, and calls `set_parent_of` on its own toplevel. Until
// `parent_changed` reaches the shell as `view.parent`, the dialog belongs to
// nothing and the layout can only put it in the middle of the screen.
//
// This starts a real headless compositor with no shell, maps a parent and a
// child xdg_toplevel by hand, binds `zxdg_exporter_v2` / `zxdg_importer_v2`,
// exports the parent, imports its handle, parents the child to it, and checks
// that the control socket hears `{"type":"view.parent","id":<child>,
// "parent":<parent>}`.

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
use wayland_protocols::xdg::foreign::zv2::client::{
    zxdg_exported_v2, zxdg_exporter_v2, zxdg_imported_v2, zxdg_importer_v2,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// A mapped window's buffer, surface handles and fd, kept alive together:
/// dropping the buffer or the surface with the window still up unmaps it.
struct Paint {
    buffer: wl_buffer::WlBuffer,
    _fd: OwnedFd,
}

struct Window {
    /// The toplevel surface exported or parented over xdg-foreign.
    surface: wl_surface::WlSurface,
    _xdg_surface: xdg_surface::XdgSurface,
    _toplevel: xdg_toplevel::XdgToplevel,
    _paint: Paint,
}

#[derive(Default)]
struct Client {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    exporter: Option<zxdg_exporter_v2::ZxdgExporterV2>,
    importer: Option<zxdg_importer_v2::ZxdgImporterV2>,
    /// The string the compositor handed over in `zxdg_exported_v2.handle`.
    exported_handle: Option<String>,
    configured: bool,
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
            "wl_compositor" => state.compositor = Some(registry.bind(name, version.min(6), qh, ())),
            "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
            "xdg_wm_base" => state.wm_base = Some(registry.bind(name, version.min(6), qh, ())),
            "zxdg_exporter_v2" => {
                state.exporter = Some(registry.bind(name, version.min(1), qh, ()))
            }
            "zxdg_importer_v2" => {
                state.importer = Some(registry.bind(name, version.min(1), qh, ()))
            }
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_surface::WlSurface);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore zxdg_exporter_v2::ZxdgExporterV2);
delegate_noop!(Client: ignore zxdg_importer_v2::ZxdgImporterV2);
delegate_noop!(Client: ignore zxdg_imported_v2::ZxdgImportedV2);

impl Dispatch<zxdg_exported_v2::ZxdgExportedV2, ()> for Client {
    fn event(
        state: &mut Self,
        _: &zxdg_exported_v2::ZxdgExportedV2,
        event: zxdg_exported_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_exported_v2::Event::Handle { handle } = event {
            state.exported_handle = Some(handle);
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
    fn event(
        _: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        _: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn paint(shm: &wl_shm::WlShm, w: i32, h: i32, color: u32, qh: &QueueHandle<Client>) -> Paint {
    let name = b"viewport-xdg-foreign\0";
    let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, 0) };
    assert!(fd >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let stride = w as usize * 4;
    let size = stride * h as usize;
    assert_eq!(
        unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) },
        0
    );
    let pixels: Vec<u32> = vec![color; w as usize * h as usize];
    let bytes =
        unsafe { std::slice::from_raw_parts(pixels.as_ptr() as *const u8, pixels.len() * 4) };
    let mut written = 0usize;
    while written < bytes.len() {
        let n = unsafe {
            libc::pwrite(
                fd.as_raw_fd(),
                bytes[written..].as_ptr() as *const libc::c_void,
                bytes.len() - written,
                written as libc::off_t,
            )
        };
        assert!(n > 0, "pwrite failed");
        written += n as usize;
    }
    let pool = shm.create_pool(
        unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
        size as i32,
        qh,
        (),
    );
    let buffer = pool.create_buffer(0, w, h, stride as i32, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Paint { buffer, _fd: fd }
}

fn make_window(
    client: &mut Client,
    queue: &mut EventQueue<Client>,
    app_id: &str,
    w: i32,
    h: i32,
) -> Window {
    let qh = queue.handle();
    let surface = client
        .compositor
        .as_ref()
        .expect("wl_compositor")
        .create_surface(&qh, ());
    let xdg = client
        .wm_base
        .as_ref()
        .expect("xdg_wm_base")
        .get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.to_owned());
    toplevel.set_title(app_id.to_owned());
    let paint = paint(client.shm.as_ref().expect("wl_shm"), w, h, 0xff30a050, &qh);
    surface.commit();
    client.configured = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.configured && Instant::now() < deadline {
        queue.roundtrip(client).expect("initial configure");
    }
    assert!(client.configured, "{app_id} was never configured");
    surface.attach(Some(&paint.buffer), 0, 0);
    surface.commit();
    queue.roundtrip(client).expect("post-configure commit");
    Window {
        surface,
        _xdg_surface: xdg,
        _toplevel: toplevel,
        _paint: paint,
    }
}

fn view_id_for(ipc: &mut common::Client, app_id: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        for message in ipc.drain(Duration::from_millis(200)) {
            if message["type"] == "view.added" && message["app_id"] == app_id {
                return message["id"].as_u64().expect("view id");
            }
        }
    }
    panic!("no view.added for {app_id}");
}

#[test]
fn an_xdg_foreign_dialog_reports_its_parent_to_the_shell() {
    let compositor = Compositor::builder("xdg-foreign-parent")
        .prefix("viewport-xdg-foreign")
        .no_shell()
        .env("VIEWPORT_LOG", "viewport=debug")
        .start();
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
    assert!(
        client.exporter.is_some(),
        "the compositor never offered zxdg_exporter_v2"
    );
    assert!(
        client.importer.is_some(),
        "the compositor never offered zxdg_importer_v2"
    );
    let mut ipc = compositor.connect();

    let parent = make_window(&mut client, &mut queue, "foreign-parent", 400, 300);
    let parent_id = view_id_for(&mut ipc, "foreign-parent");
    let child = make_window(&mut client, &mut queue, "foreign-child", 200, 150);
    let child_id = view_id_for(&mut ipc, "foreign-child");
    assert_ne!(parent_id, child_id, "both windows got the same view id");

    // Asking client exports its own toplevel and gets a handle back.
    let exported = {
        let exporter = client.exporter.as_ref().expect("zxdg_exporter_v2");
        exporter.export_toplevel(&parent.surface, &qh, ())
    };
    queue.roundtrip(&mut client).expect("exported handle");
    let handle = client
        .exported_handle
        .take()
        .expect("zxdg_exported_v2 never sent a handle");

    // The dialog's client imports that handle and makes its window a child.
    let imported = {
        let importer = client.importer.as_ref().expect("zxdg_importer_v2");
        importer.import_toplevel(handle, &qh, ())
    };
    imported.set_parent_of(&child.surface);
    queue.roundtrip(&mut client).expect("set_parent_of");

    let event = ipc.expect("view.parent");
    assert_eq!(
        event["id"].as_u64(),
        Some(child_id),
        "view.parent named the wrong child: {event}"
    );
    assert_eq!(
        event["parent"].as_u64(),
        Some(parent_id),
        "view.parent named the wrong parent: {event}"
    );

    // Keep the proxies alive until the end: dropping them would unexport and
    // invalidate the relationship this test just asserted.
    let _ = (exported, imported, parent, child);
}
