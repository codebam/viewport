// SPDX-License-Identifier: GPL-3.0-or-later

use super::{
    committed_region, ensure_commit_hook_for, reject_oversized_pending_region, resolve_region,
    SurfaceEffectData, MAX_REGION_OPERATIONS,
};
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use smithay::reexports::wayland_server::{
    backend::ClientData, protocol::wl_surface::WlSurface as ServerSurface, Client as ServerClient,
    Display, DisplayHandle,
};
use smithay::utils::{Logical, Rectangle};
use smithay::wayland::background_effect::{
    BackgroundEffectState, Capability, ExtBackgroundEffectHandler,
};
use smithay::wayland::compositor::{
    add_blocker, with_states, Barrier, CompositorClientState, CompositorHandler, CompositorState,
    RectangleKind, RegionAttributes,
};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_compositor::WlCompositor as ClientCompositor, wl_region::WlRegion, wl_registry,
    wl_surface::WlSurface as ClientSurface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1,
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};

type CommittedRects = Option<Vec<Rectangle<i32, Logical>>>;

fn current_effect_rects(surface: &ServerSurface) -> CommittedRects {
    with_states(surface, |states| {
        let data = states.data_map.get::<SurfaceEffectData>()?;
        let data = data.0.lock().unwrap_or_else(|error| error.into_inner());
        data.rects.as_ref().map(|rects| rects.as_ref().clone())
    })
}

fn current_cached_rects(surface: &ServerSurface) -> CommittedRects {
    with_states(surface, |states| {
        committed_region(states).map(|region| resolve_region(&region))
    })
}

struct TestCompositorState {
    compositor_state: CompositorState,
    surface: Option<ServerSurface>,
    post_commit_rects: Vec<CommittedRects>,
    handler_commits: usize,
    set_blur_calls: usize,
    unset_blur_calls: usize,
    rejected_blur_regions: usize,
}

impl CompositorHandler for TestCompositorState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a ServerClient) -> &'a CompositorClientState {
        &client
            .get_data::<ServerClientData>()
            .expect("test client data")
            .compositor_state
    }

    fn new_surface(&mut self, surface: &ServerSurface) {
        self.surface = Some(surface.clone());
    }

    fn commit(&mut self, _surface: &ServerSurface) {
        self.handler_commits += 1;
    }
}

impl AsMut<CompositorState> for TestCompositorState {
    fn as_mut(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }
}

smithay::delegate_dispatch2!(TestCompositorState);

/// The handlers `ViewportState` implements, against the test compositor: the
/// commit hook records what each applied commit carries, and an oversized
/// region is dropped at the handler before the commit can apply it.
impl ExtBackgroundEffectHandler for TestCompositorState {
    fn capabilities(&self) -> Capability {
        Capability::Blur
    }

    fn set_blur_region(&mut self, surface: ServerSurface, region: RegionAttributes) {
        self.set_blur_calls += 1;
        ensure_commit_hook_for::<TestCompositorState, _>(&surface, |state, surface| {
            state.post_commit_rects.push(current_effect_rects(surface));
        });
        if reject_oversized_pending_region(&surface, &region) {
            self.rejected_blur_regions += 1;
        }
    }

    fn unset_blur_region(&mut self, surface: ServerSurface) {
        self.unset_blur_calls += 1;
        ensure_commit_hook_for::<TestCompositorState, _>(&surface, |state, surface| {
            state.post_commit_rects.push(current_effect_rects(surface));
        });
    }
}

#[derive(Default)]
struct ServerClientData {
    compositor_state: CompositorClientState,
}

impl ClientData for ServerClientData {}

struct ClientSideState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientSideState {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(ClientSideState: ignore ClientCompositor);
wayland_client::delegate_noop!(ClientSideState: ignore ClientSurface);
wayland_client::delegate_noop!(ClientSideState: ignore WlRegion);
wayland_client::delegate_noop!(ClientSideState: ignore ExtBackgroundEffectManagerV1);
wayland_client::delegate_noop!(ClientSideState: ignore ExtBackgroundEffectSurfaceV1);

type ServerCommand =
    Box<dyn FnOnce(&mut TestCompositorState, &DisplayHandle, &ServerClientData) + Send + 'static>;

fn spawn_server(socket: UnixStream) -> (mpsc::Sender<ServerCommand>, JoinHandle<()>) {
    let (command_tx, command_rx) = mpsc::channel::<ServerCommand>();
    let (ready_tx, ready_rx) = mpsc::sync_channel(0);

    let thread = thread::spawn(move || {
        let mut display = Display::<TestCompositorState>::new().expect("test display");
        let mut display_handle = display.handle();
        let compositor_state = CompositorState::new::<TestCompositorState>(&display_handle);
        let _background_effect_state =
            BackgroundEffectState::new::<TestCompositorState>(&display_handle);
        let mut state = TestCompositorState {
            compositor_state,
            surface: None,
            post_commit_rects: Vec::new(),
            handler_commits: 0,
            set_blur_calls: 0,
            unset_blur_calls: 0,
            rejected_blur_regions: 0,
        };

        let client_data = Arc::new(ServerClientData::default());
        let display_client_data: Arc<dyn ClientData> = client_data.clone();
        let _client = display_handle
            .insert_client(socket, display_client_data)
            .expect("insert test client");

        ready_tx.send(()).expect("announce test server");
        loop {
            match command_rx.recv_timeout(Duration::from_millis(1)) {
                Ok(command) => command(&mut state, &display_handle, client_data.as_ref()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            display
                .dispatch_clients(&mut state)
                .expect("dispatch test clients");
            display.flush_clients().expect("flush test clients");
        }
    });

    ready_rx.recv().expect("test server ready");
    (command_tx, thread)
}

fn server_call<R>(
    commands: &mpsc::Sender<ServerCommand>,
    operation: impl FnOnce(&mut TestCompositorState, &DisplayHandle, &ServerClientData) -> R
        + Send
        + 'static,
) -> R
where
    R: Send + 'static,
{
    let (reply_tx, reply_rx) = mpsc::sync_channel(0);
    commands
        .send(Box::new(move |state, display_handle, client_data| {
            reply_tx
                .send(operation(state, display_handle, client_data))
                .unwrap_or_else(|_| panic!("test caller dropped reply channel"));
        }))
        .expect("test Wayland server stopped");
    reply_rx.recv().expect("test server reply")
}

/// Install the commit hook and a blocked transaction before the client's next
/// commit is processed.
fn stage_blocker(commands: &mpsc::Sender<ServerCommand>, blocker: Barrier) {
    server_call(commands, move |state, _, _| {
        let surface = state
            .surface
            .as_ref()
            .expect("client surface was created")
            .clone();
        ensure_commit_hook_for::<TestCompositorState, _>(&surface, |state, surface| {
            state.post_commit_rects.push(current_effect_rects(surface));
        });
        add_blocker(&surface, blocker);
    });
}

fn drain_transactions(commands: &mpsc::Sender<ServerCommand>) {
    server_call(commands, |state, display_handle, client_data| {
        client_data
            .compositor_state
            .blocker_cleared(state, display_handle);
    });
}

#[derive(Debug, PartialEq)]
struct CommitSnapshot {
    post_commit_rects: Vec<CommittedRects>,
    handler_commits: usize,
    effect_rects: CommittedRects,
    cached_rects: CommittedRects,
    set_blur_calls: usize,
    unset_blur_calls: usize,
    rejected_blur_regions: usize,
}

fn snapshot(commands: &mpsc::Sender<ServerCommand>) -> CommitSnapshot {
    server_call(commands, |state, _, _| {
        let surface = state.surface.as_ref().expect("client surface was created");
        CommitSnapshot {
            post_commit_rects: state.post_commit_rects.clone(),
            handler_commits: state.handler_commits,
            effect_rects: current_effect_rects(surface),
            cached_rects: current_cached_rects(surface),
            set_blur_calls: state.set_blur_calls,
            unset_blur_calls: state.unset_blur_calls,
            rejected_blur_regions: state.rejected_blur_regions,
        }
    })
}

fn rect(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Logical> {
    Rectangle::new((x, y).into(), (width, height).into())
}

#[derive(Clone, Copy)]
enum RegionOp {
    Add(i32, i32, i32, i32),
    Subtract(i32, i32, i32, i32),
}

impl RegionOp {
    fn attributes(self) -> (RectangleKind, Rectangle<i32, Logical>) {
        match self {
            RegionOp::Add(x, y, w, h) => (RectangleKind::Add, rect(x, y, w, h)),
            RegionOp::Subtract(x, y, w, h) => (RectangleKind::Subtract, rect(x, y, w, h)),
        }
    }
}

fn attributes(ops: &[RegionOp]) -> RegionAttributes {
    RegionAttributes {
        rects: ops.iter().map(|op| op.attributes()).collect(),
    }
}

/// A client of the test compositor, holding the protocol objects a surface
/// needs to request a background effect.
struct ClientHarness {
    commands: mpsc::Sender<ServerCommand>,
    server_thread: JoinHandle<()>,
    event_queue: wayland_client::EventQueue<ClientSideState>,
    client_state: ClientSideState,
    compositor: ClientCompositor,
    surface: ClientSurface,
    effect: ExtBackgroundEffectSurfaceV1,
}

impl ClientHarness {
    fn new() -> Self {
        let (client_socket, server_socket) = UnixStream::pair().expect("socket pair");
        let (commands, server_thread) = spawn_server(server_socket);
        let connection = Connection::from_socket(client_socket).expect("test client connection");
        let (globals, mut event_queue) =
            registry_queue_init::<ClientSideState>(&connection).expect("test registry");
        let queue_handle = event_queue.handle();
        let compositor: ClientCompositor = globals
            .bind(&queue_handle, 1..=5, ())
            .expect("wl_compositor");
        let background_effects: ExtBackgroundEffectManagerV1 = globals
            .bind(&queue_handle, 1..=1, ())
            .expect("ext_background_effect_manager_v1");
        let surface = compositor.create_surface(&queue_handle, ());
        let mut client_state = ClientSideState;
        event_queue
            .roundtrip(&mut client_state)
            .expect("create test surface");
        let effect = background_effects.get_background_effect(&surface, &queue_handle, ());
        event_queue
            .roundtrip(&mut client_state)
            .expect("get background effect object");
        Self {
            commands,
            server_thread,
            event_queue,
            client_state,
            compositor,
            surface,
            effect,
        }
    }

    fn client_region(&self, ops: &[RegionOp]) -> WlRegion {
        let queue_handle = self.event_queue.handle();
        let region = self.compositor.create_region(&queue_handle, ());
        for op in ops {
            match *op {
                RegionOp::Add(x, y, w, h) => region.add(x, y, w, h),
                RegionOp::Subtract(x, y, w, h) => region.subtract(x, y, w, h),
            }
        }
        region
    }

    fn commit(&mut self) {
        self.surface.commit();
        self.event_queue
            .roundtrip(&mut self.client_state)
            .expect("commit surface");
    }

    fn set_region(&mut self, ops: &[RegionOp]) {
        let region = self.client_region(ops);
        self.effect.set_blur_region(Some(&region));
        self.commit();
    }

    fn unset_region(&mut self) {
        self.effect.set_blur_region(None);
        self.commit();
    }

    fn snapshot(&self) -> CommitSnapshot {
        snapshot(&self.commands)
    }

    fn finish(self) {
        let Self {
            commands,
            server_thread,
            ..
        } = self;
        drop(commands);
        server_thread.join().expect("test server thread");
    }
}

#[test]
fn handler_requests_drive_blocked_commits_in_order() {
    let mut client = ClientHarness::new();

    let ops_a = [RegionOp::Add(1, 2, 30, 40)];
    let ops_b = [RegionOp::Add(10, 20, 50, 60)];
    let expected_a = resolve_region(&attributes(&ops_a));
    let expected_b = resolve_region(&attributes(&ops_b));
    let blocker_a = Barrier::new(false);
    let blocker_b = Barrier::new(false);

    stage_blocker(&client.commands, blocker_a.clone());
    client.set_region(&ops_a);

    stage_blocker(&client.commands, blocker_b.clone());
    client.set_region(&ops_b);

    let queued = client.snapshot();
    assert!(queued.post_commit_rects.is_empty());
    assert_eq!(queued.handler_commits, 0);
    assert_eq!(queued.effect_rects, None);
    assert_eq!(queued.cached_rects, None);
    assert_eq!(
        queued.set_blur_calls, 2,
        "both requests reached the handler"
    );
    assert_eq!(queued.unset_blur_calls, 0);
    assert_eq!(queued.rejected_blur_regions, 0);

    blocker_b.signal();
    drain_transactions(&client.commands);
    let b_released = client.snapshot();
    assert!(b_released.post_commit_rects.is_empty());
    assert_eq!(b_released.handler_commits, 0);
    assert_eq!(b_released.effect_rects, None);
    assert_eq!(b_released.cached_rects, None);

    blocker_a.signal();
    drain_transactions(&client.commands);
    let applied = client.snapshot();
    assert_eq!(
        applied.post_commit_rects,
        vec![Some(expected_a), Some(expected_b.clone())]
    );
    assert_eq!(applied.handler_commits, 2);
    assert_eq!(applied.effect_rects, Some(expected_b.clone()));
    assert_eq!(applied.cached_rects, Some(expected_b));
    assert_eq!(applied.set_blur_calls, 2);
    assert_eq!(applied.unset_blur_calls, 0);
    assert_eq!(applied.rejected_blur_regions, 0);

    client.finish();
}

#[test]
fn oversized_region_is_cleared_by_the_handler_at_the_commit_boundary() {
    let mut client = ClientHarness::new();

    let first = [RegionOp::Add(1, 2, 30, 40)];
    let final_region = [RegionOp::Add(10, 20, 50, 60)];
    let expected_first = resolve_region(&attributes(&first));
    let expected_final = resolve_region(&attributes(&final_region));
    let oversized = vec![RegionOp::Add(0, 0, 1, 1); MAX_REGION_OPERATIONS + 1];

    client.set_region(&first);
    let applied_first = client.snapshot();
    assert_eq!(
        applied_first.post_commit_rects,
        vec![Some(expected_first.clone())]
    );
    assert_eq!(applied_first.handler_commits, 1);
    assert_eq!(applied_first.effect_rects, Some(expected_first.clone()));
    assert_eq!(applied_first.cached_rects, Some(expected_first.clone()));
    assert_eq!(applied_first.set_blur_calls, 1);
    assert_eq!(applied_first.rejected_blur_regions, 0);

    // The handler, not a direct write to the cached state, is what drops the
    // oversized pending region before the commit applies it.
    client.set_region(&oversized);
    let rejected = client.snapshot();
    assert_eq!(rejected.post_commit_rects, vec![Some(expected_first), None]);
    assert_eq!(rejected.effect_rects, None);
    assert_eq!(rejected.cached_rects, None);
    assert_eq!(rejected.handler_commits, 2);
    assert_eq!(rejected.set_blur_calls, 2);
    assert_eq!(rejected.rejected_blur_regions, 1);

    client.set_region(&final_region);
    let recovered = client.snapshot();
    assert_eq!(recovered.handler_commits, 3);
    assert_eq!(recovered.effect_rects, Some(expected_final.clone()));
    assert_eq!(recovered.cached_rects, Some(expected_final));
    assert_eq!(recovered.set_blur_calls, 3);
    assert_eq!(recovered.rejected_blur_regions, 1);

    client.finish();
}

#[test]
fn handler_requests_drive_unset_blur_region() {
    let mut client = ClientHarness::new();

    let ordered = [
        RegionOp::Add(0, 0, 100, 100),
        RegionOp::Subtract(20, 20, 10, 10),
    ];
    let expected = resolve_region(&attributes(&ordered));
    let again = [RegionOp::Add(5, 5, 20, 20)];
    let expected_again = resolve_region(&attributes(&again));

    client.set_region(&ordered);
    let set = client.snapshot();
    assert_eq!(set.post_commit_rects, vec![Some(expected.clone())]);
    assert_eq!(set.effect_rects, Some(expected.clone()));
    assert_eq!(set.cached_rects, Some(expected.clone()));
    assert_eq!(set.set_blur_calls, 1);
    assert_eq!(set.unset_blur_calls, 0);

    client.unset_region();
    let unset = client.snapshot();
    assert_eq!(unset.post_commit_rects, vec![Some(expected.clone()), None]);
    assert_eq!(unset.handler_commits, 2);
    assert_eq!(unset.effect_rects, None);
    assert_eq!(unset.cached_rects, None);
    assert_eq!(unset.set_blur_calls, 1);
    assert_eq!(unset.unset_blur_calls, 1);
    assert_eq!(unset.rejected_blur_regions, 0);

    client.set_region(&again);
    let recovered = client.snapshot();
    assert_eq!(recovered.handler_commits, 3);
    assert_eq!(
        recovered.post_commit_rects,
        vec![Some(expected), None, Some(expected_again.clone())]
    );
    assert_eq!(recovered.effect_rects, Some(expected_again.clone()));
    assert_eq!(recovered.cached_rects, Some(expected_again));
    assert_eq!(recovered.set_blur_calls, 2);
    assert_eq!(recovered.unset_blur_calls, 1);

    client.finish();
}

#[test]
fn destroying_the_effect_object_unsets_the_blur_region_on_the_next_commit() {
    let mut client = ClientHarness::new();

    let ops = [RegionOp::Add(0, 0, 40, 30)];
    let expected = resolve_region(&attributes(&ops));

    client.set_region(&ops);
    assert_eq!(client.snapshot().effect_rects, Some(expected.clone()));

    client.effect.destroy();
    client.commit();
    let after_destroy = client.snapshot();
    assert_eq!(after_destroy.post_commit_rects, vec![Some(expected), None]);
    assert_eq!(after_destroy.handler_commits, 2);
    assert_eq!(after_destroy.effect_rects, None);
    assert_eq!(after_destroy.cached_rects, None);
    assert_eq!(
        after_destroy.unset_blur_calls, 1,
        "destroy unsets through the handler"
    );

    client.finish();
}
