// SPDX-License-Identifier: GPL-3.0-or-later
//
// Keeping the keys when nested, the way a virtual machine does.
//
// A compositor inside another compositor competes with it for every chord. The
// host sees Mod4+Return first and opens *its* terminal; the nested session
// gets whatever the host did not want. Testing a keybinding then means either
// picking one the host does not use or switching to a TTY, and both of those
// are ways of not testing the thing you meant to test.
//
// `zwp_keyboard_shortcuts_inhibit_v1` is the protocol for exactly this. A
// client asks the host to stop acting on its own shortcuts while a particular
// surface has the keyboard, and the host either agrees or does not. Viewport
// implements the *server* half already — see
// `ViewportState::shortcuts_inhibited` — so a nested Viewport asking a
// Viewport host works; a nested Viewport under anything else works as far as
// that compositor supports the protocol, and quietly does not where it does
// not.
//
// The host suppresses its shortcuts only while the inhibiting surface holds
// the keyboard, so clicking another window already hands them back. What that
// does not cover is wanting the host's chords *while* the nested window is
// where you are working, which is what a virtual machine's ungrab key is for —
// so Ctrl+Alt+G releases and takes it back, the chord QEMU and virt-manager
// use, chosen because it is the one already in people's hands.
//
// This is the only place this compositor is a Wayland *client*. winit owns the
// connection and does not expose the protocol, so the objects here ride on the
// same `wl_display` through a second event queue: `Backend::from_foreign_display`
// hands the pointer back to wayland-client without taking ownership of it, and
// dropping everything here leaves winit's connection untouched.

use std::os::raw::c_void;

use wayland_client::protocol::{wl_registry, wl_seat, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1 as manager, zwp_keyboard_shortcuts_inhibitor_v1,
};

/// The inhibitor, and everything holding it up.
///
/// Kept whole because every object in it has to outlive the request; releasing
/// the inhibitor tells the host it may act on its own chords again.
///
/// Wayland proxies do not send destructor requests when they are dropped, so
/// [`Drop`] sends the inhibitor's, the manager's and (where the host supports
/// it) the seat's explicitly and flushes them. Without that the host keeps the
/// shortcut inhibition active until the foreign `wl_display` disconnects.
pub struct Capture {
    connection: Connection,
    queue: wayland_client::EventQueue<Globals>,
    manager: manager::ZwpKeyboardShortcutsInhibitManagerV1,
    seat: wl_seat::WlSeat,
    surface: wl_surface::WlSurface,
    /// The inhibitor, while there is one. `None` after Ctrl+Alt+G, which is
    /// the whole of what "released" means: destroying it is what tells the
    /// host it may act on its own chords again.
    inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
    /// Dispatch state for `queue`. Empty after setup: the registry that binds
    /// globals is local to `start`, so only answers from the bound objects
    /// arrive here, and the queue is dispatched into this rather than into a
    /// fresh temporary on every call.
    events: Globals,
}

impl Capture {
    /// Whether the keys are currently ours.
    pub fn held(&self) -> bool {
        self.inhibitor.is_some()
    }

    /// Take the keyboard, or give it back. Returns what it is now.
    pub fn toggle(&mut self) -> bool {
        match self.inhibitor.take() {
            Some(inhibitor) => {
                inhibitor.destroy();
                tracing::info!("keyboard released to the host; Ctrl+Alt+G takes it back");
            }
            None => {
                let handle = self.queue.handle();
                self.inhibitor =
                    Some(
                        self.manager
                            .inhibit_shortcuts(&self.surface, &self.seat, &handle, ()),
                    );
                tracing::info!("keyboard captured; Ctrl+Alt+G releases it");
            }
        }
        // Flushed without a roundtrip: waiting for the host's answer here
        // would block the compositor's own event loop on another process, and
        // the answer is not needed to know what was asked for. Flushing now is
        // still required — otherwise the request sits in the outgoing buffer
        // until something else flushes it, and a release does not take effect
        // until the next key. The host's active/inactive reply arrives on this
        // queue and `poll` dispatches it; errors are reported rather than
        // silently dropped.
        self.poll();
        self.held()
    }

    /// Dispatch whatever the host has answered and flush anything still
    /// outgoing. Never blocks, and never waits for an answer.
    ///
    /// Called once per frame: the queue is otherwise only touched on the
    /// toggle chord, and every host focus change emits active/inactive events
    /// to it, so leaving it undispatched grows the queue for the life of the
    /// session.
    pub fn poll(&mut self) {
        self.dispatch_pending();
        if let Err(error) = self.connection.flush() {
            tracing::debug!("could not flush keyboard-capture requests: {error}");
        }
    }

    /// Dispatch the events already on this queue, returning how many were
    /// handled.
    fn dispatch_pending(&mut self) -> usize {
        match self.queue.dispatch_pending(&mut self.events) {
            Ok(dispatched) => dispatched,
            Err(error) => {
                tracing::debug!("could not dispatch keyboard-capture events: {error}");
                0
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Proxies do not send destructor requests on drop: without these the
        // host keeps the inhibitor active — and the manager object bound —
        // until the foreign wl_display goes away, which for the nested window
        // is the end of the session.
        if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
        }
        if let Some(manager) = self.events.manager.take() {
            manager.destroy();
        }
        self.manager.destroy();
        // wl_seat only has a destructor request from version 5; an older
        // host's seat object simply stays until the connection ends.
        if self.seat.version() >= 5 {
            self.seat.release();
        }
        if let Err(error) = self.connection.flush() {
            tracing::debug!("could not flush keyboard-capture teardown: {error}");
        }
    }
}

#[derive(Default)]
struct Globals {
    manager: Option<manager::ZwpKeyboardShortcutsInhibitManagerV1>,
    seat: Option<wl_seat::WlSeat>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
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
            "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(1), handle, ()));
            }
            // Any seat will do: this compositor has one, and so does every
            // host it is plausibly nested inside. The first is taken rather
            // than the one named, because a nested session has no way to know
            // which seat its window is being typed into. Version 5 is the
            // first with `wl_seat.release`, so a seat bound at it can be
            // destroyed instead of outliving `Capture`; an older host gets the
            // version it offers.
            "wl_seat" if state.seat.is_none() => {
                state.seat = Some(registry.bind(name, version.min(5), handle, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Globals {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<manager::ZwpKeyboardShortcutsInhibitManagerV1, ()> for Globals {
    fn event(
        _: &mut Self,
        _: &manager::ZwpKeyboardShortcutsInhibitManagerV1,
        _: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1, ()>
    for Globals
{
    fn event(
        _: &mut Self,
        _: &zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Reported rather than acted on. Which state it is in is the host's
        // business, and the only thing this end can do about "inactive" is
        // say so — a host that declines has declined.
        match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => {
                tracing::info!("the host is holding its shortcuts back; keys are ours");
            }
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => {
                tracing::info!("the host has taken its shortcuts back");
            }
            _ => {}
        }
    }
}

/// Ask the host to stop acting on its own shortcuts while this window has the
/// keyboard.
///
/// # Safety
///
/// `display` and `surface` must be the `wl_display` and `wl_surface` pointers
/// of a live window — winit's, in practice, which owns both for as long as the
/// backend does.
pub unsafe fn keep_the_keys(display: *mut c_void, surface: *mut c_void) -> anyhow::Result<Capture> {
    use wayland_client::backend::Backend;

    // Borrowed, not adopted: `from_foreign_display` does not take ownership,
    // so winit goes on driving its own queue and this one only ever sends the
    // handful of requests below.
    let backend = unsafe { Backend::from_foreign_display(display.cast()) };
    let connection = Connection::from_backend(backend);
    let queue = connection.new_event_queue();

    // The surface belongs to winit and this only names it. `from_id` is the
    // way to speak about an object this queue did not create.
    let id = unsafe {
        wayland_client::backend::ObjectId::from_ptr(
            wl_surface::WlSurface::interface(),
            surface.cast(),
        )
    }?;
    let surface = wl_surface::WlSurface::from_id(&connection, id)?;

    start(connection, queue, surface)
}

/// Bind the host's shortcut-inhibition manager and seat on `queue`, take the
/// keyboard, and return the whole arrangement.
///
/// Split out of [`keep_the_keys`] so tests can drive the setup over a real
/// Wayland connection without a foreign `wl_display` pointer; everything after
/// the raw-pointer conversion is the same code in production and tests.
fn start(
    connection: Connection,
    mut queue: wayland_client::EventQueue<Globals>,
    surface: wl_surface::WlSurface,
) -> anyhow::Result<Capture> {
    let handle = queue.handle();
    let mut globals = Globals::default();
    let _registry = connection.display().get_registry(&handle, ());
    // Twice: the first pass delivers the globals, and the binds it makes are
    // only sent on the second. If either fails, anything already bound is
    // destroyed rather than left on the host for the life of the connection.
    let bound = (|| -> anyhow::Result<()> {
        queue.roundtrip(&mut globals)?;
        queue.roundtrip(&mut globals)?;
        Ok(())
    })();
    if let Err(error) = bound {
        release_proxies(&connection, globals.manager.take(), globals.seat.take());
        return Err(error);
    }

    let Some(manager) = globals.manager.take() else {
        release_proxies(&connection, None, globals.seat.take());
        anyhow::bail!("the host does not offer zwp_keyboard_shortcuts_inhibit_manager_v1");
    };
    let Some(seat) = globals.seat.take() else {
        release_proxies(&connection, Some(manager), None);
        anyhow::bail!("the host offered no wl_seat");
    };

    let inhibitor = manager.inhibit_shortcuts(&surface, &seat, &handle, ());
    let mut capture = Capture {
        connection,
        queue,
        manager,
        seat,
        surface,
        inhibitor: Some(inhibitor),
        // The registry was a local of this function and is gone; the state is
        // empty for the life of the queue. If it were not, Drop destroys a
        // manager bound here too.
        events: globals,
    };
    // Setup may wait for the host once, so the caller knows the inhibitor
    // exists before the first frame. A failure drops `capture`, whose `Drop`
    // destroys the inhibitor and manager and flushes.
    if let Err(error) = capture.queue.roundtrip(&mut capture.events) {
        return Err(error.into());
    }
    Ok(capture)
}

/// Destroy the globals this module bound that have a destructor request.
///
/// A Wayland proxy does not send one on drop, so anything abandoned without
/// this stays alive on the host for the life of the connection.
fn release_proxies(
    connection: &Connection,
    manager: Option<manager::ZwpKeyboardShortcutsInhibitManagerV1>,
    seat: Option<wl_seat::WlSeat>,
) {
    if let Some(manager) = manager {
        manager.destroy();
    }
    if let Some(seat) = seat {
        if seat.version() >= 5 {
            seat.release();
        }
    }
    if let Err(error) = connection.flush() {
        tracing::debug!("could not flush keyboard-capture teardown: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::net::UnixStream;
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use smithay::reexports::wayland_server::{
        backend::{ClientData, ClientId},
        protocol::{wl_seat::WlSeat as ServerSeat, wl_surface::WlSurface as ServerSurface},
        Client as ServerClient, DataInit, Dispatch as ServerDispatch, Display, DisplayHandle,
        GlobalDispatch, New, Resource,
    };
    use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState};
    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::wl_compositor::WlCompositor as ClientCompositor;
    use wayland_client::protocol::wl_surface::WlSurface as ClientSurface;
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::server::{
        zwp_keyboard_shortcuts_inhibit_manager_v1 as server_manager,
        zwp_keyboard_shortcuts_inhibitor_v1 as server_inhibitor,
    };

    #[derive(Default)]
    struct ServerClientData {
        compositor_state: CompositorClientState,
    }

    impl ClientData for ServerClientData {}

    struct CaptureServerState {
        compositor_state: CompositorState,
        manager: Option<server_manager::ZwpKeyboardShortcutsInhibitManagerV1>,
        inhibitor: Option<server_inhibitor::ZwpKeyboardShortcutsInhibitorV1>,
        inhibitors_created: usize,
        inhibitors_destroyed: usize,
        manager_destroyed: usize,
        seats_released: usize,
    }

    impl CompositorHandler for CaptureServerState {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor_state
        }

        fn client_compositor_state<'a>(
            &self,
            client: &'a ServerClient,
        ) -> &'a CompositorClientState {
            &client
                .get_data::<ServerClientData>()
                .expect("test client data")
                .compositor_state
        }

        fn commit(&mut self, _surface: &ServerSurface) {}
    }

    impl AsMut<CompositorState> for CaptureServerState {
        fn as_mut(&mut self) -> &mut CompositorState {
            &mut self.compositor_state
        }
    }

    smithay::delegate_dispatch2!(CaptureServerState);

    impl GlobalDispatch<server_manager::ZwpKeyboardShortcutsInhibitManagerV1, ()>
        for CaptureServerState
    {
        fn bind(
            state: &mut Self,
            _dh: &DisplayHandle,
            _client: &ServerClient,
            resource: New<server_manager::ZwpKeyboardShortcutsInhibitManagerV1>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            state.manager = Some(data_init.init(resource, ()));
        }
    }

    impl ServerDispatch<server_manager::ZwpKeyboardShortcutsInhibitManagerV1, ()>
        for CaptureServerState
    {
        fn request(
            state: &mut Self,
            _client: &ServerClient,
            _manager: &server_manager::ZwpKeyboardShortcutsInhibitManagerV1,
            request: server_manager::Request,
            _data: &(),
            _dh: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                server_manager::Request::InhibitShortcuts {
                    id,
                    surface: _,
                    seat: _,
                } => {
                    state.inhibitors_created += 1;
                    state.inhibitor = Some(data_init.init(id, ()));
                }
                server_manager::Request::Destroy => {}
                _ => {}
            }
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            _manager: &server_manager::ZwpKeyboardShortcutsInhibitManagerV1,
            _data: &(),
        ) {
            state.manager = None;
            state.manager_destroyed += 1;
        }
    }

    impl ServerDispatch<server_inhibitor::ZwpKeyboardShortcutsInhibitorV1, ()> for CaptureServerState {
        fn request(
            _state: &mut Self,
            _client: &ServerClient,
            _inhibitor: &server_inhibitor::ZwpKeyboardShortcutsInhibitorV1,
            request: server_inhibitor::Request,
            _data: &(),
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            // An inhibitor's only request is Destroy, and its teardown runs in
            // `destroyed` below; there is nothing to do on the request itself.
            if let server_inhibitor::Request::Destroy = request {}
        }

        fn destroyed(
            state: &mut Self,
            _client: ClientId,
            _inhibitor: &server_inhibitor::ZwpKeyboardShortcutsInhibitorV1,
            _data: &(),
        ) {
            state.inhibitor = None;
            state.inhibitors_destroyed += 1;
        }
    }

    impl GlobalDispatch<ServerSeat, ()> for CaptureServerState {
        fn bind(
            _state: &mut Self,
            _dh: &DisplayHandle,
            _client: &ServerClient,
            resource: New<ServerSeat>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl ServerDispatch<ServerSeat, ()> for CaptureServerState {
        fn request(
            _state: &mut Self,
            _client: &ServerClient,
            _seat: &ServerSeat,
            _request: <ServerSeat as Resource>::Request,
            _data: &(),
            _dh: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
        }

        fn destroyed(state: &mut Self, _client: ClientId, _seat: &ServerSeat, _data: &()) {
            state.seats_released += 1;
        }
    }

    type ServerCommand = Box<dyn FnOnce(&mut CaptureServerState) + Send + 'static>;

    fn spawn_server(socket: UnixStream, with_manager: bool, with_seat: bool) -> ServerHandle {
        let (command_tx, command_rx) = mpsc::channel::<ServerCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel(0);

        let thread = thread::spawn(move || {
            let mut display = Display::<CaptureServerState>::new().expect("test display");
            let mut display_handle = display.handle();
            let compositor_state = CompositorState::new::<CaptureServerState>(&display_handle);
            if with_manager {
                display_handle.create_global::<CaptureServerState, server_manager::ZwpKeyboardShortcutsInhibitManagerV1, _>(1, ());
            }
            if with_seat {
                display_handle.create_global::<CaptureServerState, ServerSeat, _>(5, ());
            }
            let client_data = Arc::new(ServerClientData::default());
            let display_client_data: Arc<dyn ClientData> = client_data.clone();
            let _client = display_handle
                .insert_client(socket, display_client_data)
                .expect("insert test client");
            let mut state = CaptureServerState {
                compositor_state,
                manager: None,
                inhibitor: None,
                inhibitors_created: 0,
                inhibitors_destroyed: 0,
                manager_destroyed: 0,
                seats_released: 0,
            };

            ready_tx.send(()).expect("announce test server");
            loop {
                match command_rx.recv_timeout(Duration::from_millis(1)) {
                    Ok(command) => command(&mut state),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if display.dispatch_clients(&mut state).is_err() {
                    break;
                }
                let _ = display.flush_clients();
            }
        });

        ready_rx.recv().expect("test server ready");
        ServerHandle {
            commands: Some(command_tx),
            thread: Some(thread),
        }
    }

    struct ServerHandle {
        commands: Option<mpsc::Sender<ServerCommand>>,
        thread: Option<JoinHandle<()>>,
    }

    impl ServerHandle {
        fn call<R: Send + 'static>(
            &self,
            operation: impl FnOnce(&mut CaptureServerState) -> R + Send + 'static,
        ) -> R {
            let (reply_tx, reply_rx) = mpsc::sync_channel(0);
            self.commands
                .as_ref()
                .expect("test server stopped")
                .send(Box::new(move |state| {
                    let _ = reply_tx.send(operation(state));
                }))
                .expect("test server stopped");
            reply_rx.recv().expect("test server reply")
        }

        fn send(&self, command: ServerCommand) {
            self.commands
                .as_ref()
                .expect("test server stopped")
                .send(command)
                .expect("test server stopped");
        }
    }

    impl Drop for ServerHandle {
        fn drop(&mut self) {
            self.commands.take();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct ClientState;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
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

    wayland_client::delegate_noop!(ClientState: ClientCompositor);
    wayland_client::delegate_noop!(ClientState: ignore ClientSurface);

    struct Harness {
        connection: Connection,
        client_events: wayland_client::EventQueue<ClientState>,
        client_state: ClientState,
        surface: ClientSurface,
        // Last, so the connection and its queues close before the server
        // thread is joined.
        server: ServerHandle,
    }

    impl Harness {
        fn new(with_manager: bool, with_seat: bool) -> Self {
            let (client_socket, server_socket) = UnixStream::pair().expect("socket pair");
            let server = spawn_server(server_socket, with_manager, with_seat);
            let connection = Connection::from_socket(client_socket).expect("test client");
            let (globals, mut client_events) =
                registry_queue_init::<ClientState>(&connection).expect("test registry");
            let queue_handle = client_events.handle();
            let compositor: ClientCompositor = globals
                .bind(&queue_handle, 1..=5, ())
                .expect("wl_compositor");
            let surface = compositor.create_surface(&queue_handle, ());
            let mut client_state = ClientState;
            client_events
                .roundtrip(&mut client_state)
                .expect("create client surface");
            Self {
                connection,
                client_events,
                client_state,
                surface,
                server,
            }
        }

        fn start(&self) -> anyhow::Result<Capture> {
            let queue = self.connection.new_event_queue::<Globals>();
            start(self.connection.clone(), queue, self.surface.clone())
        }

        fn start_error(&self) -> anyhow::Error {
            match self.start() {
                Ok(_) => panic!("setup should have failed"),
                Err(error) => error,
            }
        }

        /// Wait for the server to process every request sent so far, and let
        /// the client read what the server wrote. Events for the capture
        /// queue are left in its buffer for `Capture::dispatch_pending`.
        fn exchange(&mut self) {
            self.connection.flush().expect("flush client requests");
            self.connection.roundtrip().expect("client roundtrip");
            let _ = self.client_events.dispatch_pending(&mut self.client_state);
        }
    }

    #[test]
    fn toggle_inhibits_and_releases() {
        let mut harness = Harness::new(true, true);
        let mut capture = harness.start().expect("capture starts");
        assert!(capture.held());
        assert_eq!(
            harness
                .server
                .call(|state| (state.inhibitors_created, state.inhibitors_destroyed)),
            (1, 0)
        );

        assert!(!capture.toggle(), "toggling releases the keyboard");
        harness.exchange();
        assert_eq!(
            harness
                .server
                .call(|state| (state.inhibitors_created, state.inhibitors_destroyed)),
            (1, 1)
        );

        assert!(capture.toggle(), "toggling again takes the keyboard");
        harness.exchange();
        assert_eq!(
            harness
                .server
                .call(|state| (state.inhibitors_created, state.inhibitors_destroyed)),
            (2, 1)
        );
    }

    #[test]
    fn dropping_capture_destroys_the_inhibitor_manager_and_releases_the_seat() {
        let mut harness = Harness::new(true, true);
        let capture = harness.start().expect("capture starts");
        assert_eq!(
            harness.server.call(|state| (
                state.inhibitors_created,
                state.inhibitors_destroyed,
                state.manager_destroyed,
                state.seats_released,
            )),
            (1, 0, 0, 0)
        );

        drop(capture);
        harness.exchange();
        assert_eq!(
            harness.server.call(|state| (
                state.inhibitors_destroyed,
                state.manager_destroyed,
                state.seats_released,
            )),
            (1, 1, 1),
            "Drop sends the inhibitor and manager destructors and releases the seat"
        );
    }

    #[test]
    fn setup_failure_destroys_the_globals_it_already_bound() {
        // The manager was bound before the missing seat was noticed: it must
        // be destroyed rather than left on the host for the life of the
        // connection.
        let mut harness = Harness::new(true, false);
        let error = harness.start_error();
        assert!(error.to_string().contains("wl_seat"), "{error:#}");
        harness.exchange();
        assert_eq!(
            harness
                .server
                .call(|state| (state.manager_destroyed, state.seats_released)),
            (1, 0),
            "the bound manager is destroyed when setup gives up"
        );

        // The other way round: the seat was bound before the missing manager
        // was noticed, and is released on the way out.
        let mut harness = Harness::new(false, true);
        let error = harness.start_error();
        assert!(
            error.to_string().contains("keyboard_shortcuts_inhibit"),
            "{error:#}"
        );
        harness.exchange();
        assert_eq!(
            harness
                .server
                .call(|state| (state.manager_destroyed, state.seats_released)),
            (0, 1),
            "the bound seat is released when setup gives up"
        );
    }

    #[test]
    fn polling_dispatches_the_hosts_answers_so_the_queue_does_not_grow() {
        let mut harness = Harness::new(true, true);
        let mut capture = harness.start().expect("capture starts");

        assert!(harness.server.call(|state| {
            state
                .inhibitor
                .as_ref()
                .map(|inhibitor| inhibitor.active())
                .is_some()
        }));
        harness.exchange();
        assert_eq!(
            capture.dispatch_pending(),
            1,
            "the host's active answer is dispatched without a toggle"
        );

        assert!(harness.server.call(|state| {
            state
                .inhibitor
                .as_ref()
                .map(|inhibitor| inhibitor.inactive())
                .is_some()
        }));
        harness.exchange();
        assert_eq!(capture.dispatch_pending(), 1);
        assert_eq!(
            capture.dispatch_pending(),
            0,
            "the queue drains instead of accumulating"
        );
        capture.poll();
        assert_eq!(capture.dispatch_pending(), 0);
    }

    #[test]
    fn toggle_does_not_wait_for_the_host() {
        let mut harness = Harness::new(true, true);
        let mut capture = harness.start().expect("capture starts");

        // Hold the server inside a command so it cannot dispatch or answer
        // anything while toggle runs. A roundtrip in toggle would never
        // return.
        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::sync_channel(0);
        harness.server.send(Box::new(move |_| {
            let _ = ready_tx.send(());
            let _ = hold_rx.recv();
        }));
        ready_rx.recv().expect("server is holding");

        let (result_tx, result_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _ = result_tx.send(capture.toggle());
            });
            let outcome = result_rx.recv_timeout(Duration::from_secs(2));
            hold_tx.send(()).expect("release the server");
            match outcome {
                Ok(released) => assert!(!released, "the toggle released the keyboard"),
                Err(error) => panic!("toggle waited for the host instead of returning: {error}"),
            }
        });

        harness.exchange();
        assert_eq!(
            harness.server.call(|state| state.inhibitors_destroyed),
            1,
            "the release request was flushed and processed once the host could read it"
        );
    }
}
