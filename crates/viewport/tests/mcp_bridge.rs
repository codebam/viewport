// SPDX-License-Identifier: GPL-3.0-or-later
//
// `viewport mcp` against a real headless compositor with real native Wayland
// windows.
//
// What only an integration test can show: that the bridge opens ONE control
// socket for the whole session, that a fused capture returns tokens for live
// windows, that a token click injects pointer input that the window actually
// observes, that the in-call capture_after returns a diff and confirms the
// focus change, that an expired token is refused rather than acted on, that
// diff reads and wait_for work on the same connection, that run_steps stops at
// the first failure with one trailing observe, and that a locked session comes
// back as a structured `session_locked` code instead of hanging or pretending
// success.

mod common;

use common::{Client as IpcClient, Compositor};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

// ---------------------------------------------------------------------------
// Test bridge client (spawns `viewport mcp` and speaks JSON-RPC on its pipes)

struct BridgeClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Drop for BridgeClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_line_timeout(reader: &mut BufReader<ChildStdout>, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            panic!("timed out waiting for a response from `viewport mcp`");
        }
        let mut fds = libc::pollfd {
            fd: reader.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; poll does not retain the pointer.
        let ready =
            unsafe { libc::poll(&mut fds, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if ready > 0 {
            break;
        }
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if ready == 0 {
            panic!("timed out waiting for a response from `viewport mcp`");
        }
        panic!(
            "poll on `viewport mcp` stdout failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("read bridge stdout");
    assert_ne!(read, 0, "`viewport mcp` closed its stdout");
    line
}

impl BridgeClient {
    fn start(socket: &Path, grim: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_viewport"));
        command
            .arg("mcp")
            .env_remove("VIEWPORT_SOCKET")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_RUNTIME_DIR")
            .env("VIEWPORT_SOCKET", socket)
            .env("VIEWPORT_MCP_GRIM", grim)
            .env("VIEWPORT_MCP_TIMEOUT_MS", "5000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("could not spawn `viewport mcp`");
        let stdin = child.stdin.take().expect("bridge stdin");
        let stdout = BufReader::new(child.stdout.take().expect("bridge stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn write_message(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write bridge stdin");
        self.stdin.flush().expect("flush bridge stdin");
    }

    fn notify(&mut self, method: &str) {
        self.write_message(&json!({"jsonrpc": "2.0", "method": method}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let line = read_line_timeout(&mut self.stdout, Duration::from_secs(15));
        let response: Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|error| panic!("bridge sent invalid JSON ({error}): {line:?}"));
        assert_eq!(
            response["id"].as_u64(),
            Some(id),
            "response id mismatch: {response}"
        );
        assert!(
            response.get("error").is_none(),
            "protocol error for {method}: {response}"
        );
        response["result"].clone()
    }

    fn tool_result(&mut self, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({"name": "viewport", "arguments": arguments}),
        )
    }

    fn tool(&mut self, arguments: Value) -> Value {
        let result = self.tool_result(arguments);
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool result has no text content: {result}"));
        serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("tool text is not JSON ({error}): {text}"))
    }

    fn tool_err(&mut self, arguments: Value) -> Value {
        let result = self.tool_result(arguments);
        assert_eq!(
            result["isError"], true,
            "expected an isError tool result: {result}"
        );
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool error has no text content: {result}"));
        serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("tool error text is not JSON ({error}): {text}"))
    }
}

/// The bridge's distinct open socket endpoints (not descriptors: the reader
/// half is a dup of the writer's fd, so one control-socket connection is two
/// fds pointing at the same `socket:[inode]`).
fn socket_fds(pid: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return 0;
    };
    let mut targets: Vec<String> = entries
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .map(|target| target.to_string_lossy().into_owned())
        .filter(|target| target.starts_with("socket:["))
        .collect();
    targets.sort();
    targets.dedup();
    targets.len()
}

fn child_processes(pid: u32) -> usize {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    let mut count = 0;
    for task in tasks.flatten() {
        if let Ok(text) = std::fs::read_to_string(task.path().join("children")) {
            count += text.split_whitespace().count();
        }
    }
    count
}

fn stub_grim(tag: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path =
        std::env::temp_dir().join(format!("viewport-mcp-grim-{}-{tag}.sh", std::process::id()));
    std::fs::write(&path, "#!/bin/sh\nprintf 'stub-png-bytes'\n").expect("write stub grim");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub grim");
    path
}

/// A stub grim that records every argv line into a sidecar log and returns the
/// same 14 stub bytes, so a test can assert the exact screenshot selection
/// flags without a real compositor.
fn recording_stub_grim(tag: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let base = std::env::temp_dir().join(format!(
        "viewport-mcp-grim-record-{}-{tag}",
        std::process::id()
    ));
    let path = base.with_extension("sh");
    let log = base.with_extension("args");
    let _ = std::fs::remove_file(&log);
    let script = format!(
        "#!/bin/sh\n: > '{log}'\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> '{log}'; done\nprintf 'stub-png-bytes'\n",
        log = log.display()
    );
    std::fs::write(&path, script).expect("write recording stub grim");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod recording stub grim");
    (path, log)
}

fn recorded_grim_args(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// A real native Wayland client: two toplevels and the seat objects that let
// the test observe the pointer, wheel and keyboard events the bridge injects.

struct Paint {
    app_id: String,
    surface: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _toplevel: xdg_toplevel::XdgToplevel,
    _buffer: wl_buffer::WlBuffer,
    _fd: OwnedFd,
}

#[derive(Default)]
struct Target {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    windows: Vec<Paint>,
    configured: bool,
    closed: bool,
    pointer_surface: Option<ObjectId>,
    pointer_pos: Option<(f64, f64)>,
    buttons: Vec<(u32, bool)>,
    axes: Vec<(String, f64)>,
    keyboard_surface: Option<ObjectId>,
    keys: Vec<(u32, bool)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Target {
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
            "wl_seat" => {
                let seat: wl_seat::WlSeat = registry.bind(name, version.min(5), qh, ());
                state.pointer = Some(seat.get_pointer(qh, ()));
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            _ => {}
        }
    }
}

delegate_noop!(Target: ignore wl_compositor::WlCompositor);
delegate_noop!(Target: ignore wl_shm::WlShm);
delegate_noop!(Target: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Target: ignore wl_surface::WlSurface);
delegate_noop!(Target: ignore wl_buffer::WlBuffer);
delegate_noop!(Target: ignore wl_seat::WlSeat);

impl Dispatch<wl_pointer::WlPointer, ()> for Target {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_surface = Some(surface.id());
                state.pointer_pos = Some((surface_x, surface_y));
            }
            wl_pointer::Event::Leave { surface, .. }
                if state.pointer_surface.as_ref() == Some(&surface.id()) =>
            {
                state.pointer_surface = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => state.pointer_pos = Some((surface_x, surface_y)),
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => state.buttons.push((
                button,
                matches!(button_state, WEnum::Value(wl_pointer::ButtonState::Pressed)),
            )),
            wl_pointer::Event::Axis { axis, value, .. } => {
                let name = match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => "vertical",
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => "horizontal",
                    _ => "other",
                };
                state.axes.push((name.to_owned(), value));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Target {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                state.keyboard_surface = Some(surface.id());
            }
            wl_keyboard::Event::Leave { surface, .. }
                if state.keyboard_surface.as_ref() == Some(&surface.id()) =>
            {
                state.keyboard_surface = None;
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => state.keys.push((
                key,
                matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Pressed)),
            )),
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Target {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for Target {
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

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Target {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.closed = true;
        }
    }
}

fn paint(
    shm: &wl_shm::WlShm,
    w: i32,
    h: i32,
    color: u32,
    qh: &QueueHandle<Target>,
) -> (wl_buffer::WlBuffer, OwnedFd) {
    let name = b"viewport-mcp-probe\0";
    let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, 0) };
    assert!(fd >= 0, "memfd_create failed");
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let stride = w as usize * 4;
    let size = stride * h as usize;
    assert_eq!(
        unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) },
        0,
        "ftruncate failed"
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
    (buffer, fd)
}

fn make_window(target: &mut Target, queue: &mut EventQueue<Target>, app_id: &str, w: i32, h: i32) {
    let qh = queue.handle();
    let surface = target
        .compositor
        .as_ref()
        .expect("wl_compositor")
        .create_surface(&qh, ());
    let xdg = target
        .wm_base
        .as_ref()
        .expect("xdg_wm_base")
        .get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.to_owned());
    toplevel.set_title(app_id.to_owned());
    let (buffer, fd) = paint(target.shm.as_ref().expect("wl_shm"), w, h, 0xff3050a0, &qh);
    surface.commit();
    target.configured = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !target.configured && Instant::now() < deadline {
        queue.roundtrip(target).expect("initial configure");
    }
    assert!(target.configured, "{app_id} was never configured");
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    queue.roundtrip(target).expect("mapped commit");
    target.windows.push(Paint {
        app_id: app_id.to_owned(),
        surface,
        _xdg: xdg,
        _toplevel: toplevel,
        _buffer: buffer,
        _fd: fd,
    });
}

fn pump(connection: &Connection, queue: &mut EventQueue<Target>, target: &mut Target) -> bool {
    if let Some(guard) = connection.prepare_read() {
        if let Err(error) = guard.read() {
            let empty =
                matches!(&error, WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock);
            if !empty {
                return false;
            }
        }
    }
    queue.dispatch_pending(target).expect("dispatch");
    connection.flush().is_ok()
}

fn wait_until(
    connection: &Connection,
    queue: &mut EventQueue<Target>,
    target: &mut Target,
    within: Duration,
    done: impl Fn(&Target) -> bool,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        assert!(
            pump(connection, queue, target),
            "the window connection died"
        );
        if done(target) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done(target)
}

fn open_connection(compositor: &Compositor, display: &str) -> Connection {
    Connection::from_socket(
        UnixStream::connect(compositor.runtime_dir().join(display)).expect("Wayland socket"),
    )
    .expect("Wayland connection")
}

fn view_id_for(ipc: &mut IpcClient, app_id: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        ipc.send(r#"{"type":"view.query"}"#);
        for message in ipc.until("viewport.snapshot.complete") {
            if message["type"] == "view.added" && message["app_id"] == app_id {
                return message["id"].as_u64().expect("view id");
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("no view.added for {app_id}");
}

fn wait_for_rect(ipc: &mut IpcClient, id: u64, x: i64, y: i64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        ipc.send(r#"{"type":"view.query"}"#);
        for message in ipc.until("viewport.snapshot.complete") {
            if message["type"] == "view.added"
                && message["id"].as_u64() == Some(id)
                && message["rect"]["x"].as_i64() == Some(x)
                && message["rect"]["y"].as_i64() == Some(y)
            {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("window {id} never reached rect ({x}, {y})");
}

#[test]
fn bridge_fuses_capture_token_actions_and_after_capture_on_one_socket() {
    let compositor = Compositor::builder("mcp-bridge")
        .prefix("viewport-mcp")
        .no_shell()
        .start();
    let mut ipc = compositor.connect();
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");
    let connection = open_connection(&compositor, &display);
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut target = Target::default();
    queue.roundtrip(&mut target).expect("globals");
    make_window(&mut target, &mut queue, "subject-a", 300, 200);
    make_window(&mut target, &mut queue, "subject-b", 300, 200);
    let id_a = view_id_for(&mut ipc, "subject-a");
    let id_b = view_id_for(&mut ipc, "subject-b");
    let surface_b = target
        .windows
        .iter()
        .find(|window| window.app_id == "subject-b")
        .expect("subject-b window")
        .surface
        .id();
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id_a},"x":100,"y":100,"width":300,"height":200}}"#
    ));
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id_b},"x":600,"y":100,"width":300,"height":200}}"#
    ));
    wait_for_rect(&mut ipc, id_a, 100, 100);
    wait_for_rect(&mut ipc, id_b, 600, 100);

    let grim = stub_grim("main");
    let mut bridge = BridgeClient::start(&compositor.socket, &grim);

    let init = bridge.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "mcp-bridge-test", "version": "1"}
        }),
    );
    assert_eq!(init["serverInfo"]["name"], "viewport", "{init}");
    assert!(
        init["instructions"]
            .as_str()
            .expect("instructions")
            .contains("capture"),
        "{init}"
    );
    bridge.notify("notifications/initialized");
    let tools = bridge.request("tools/list", json!({}));
    let tool_list = tools["tools"].as_array().expect("tools array");
    assert_eq!(
        tool_list.len(),
        1,
        "one tool, as the harness registrations expect"
    );
    assert_eq!(tool_list[0]["name"], "viewport");
    let actions = tool_list[0]["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum");
    for expected in [
        "capture",
        "screenshot",
        "click",
        "scroll",
        "type",
        "key",
        "set_value",
        "wait_for",
        "run_steps",
    ] {
        assert!(
            actions
                .iter()
                .any(|action| action.as_str() == Some(expected)),
            "missing action {expected} in {actions:?}"
        );
    }

    // ---- compact JSON by default, pretty opt-in, and capture bounding knobs
    let compact = bridge.tool_result(json!({
        "action": "capture",
        "elements": false,
        "window": "subject-a"
    }));
    let compact_text = compact["content"][0]["text"]
        .as_str()
        .expect("compact text");
    assert!(
        !compact_text.contains('\n'),
        "tool payload defaults to compact JSON: {compact_text}"
    );
    let compact_capture: Value =
        serde_json::from_str(compact_text).expect("compact capture JSON parses");
    assert_eq!(compact_capture["ok"], true, "{compact_capture}");
    let compact_windows = compact_capture["windows"]
        .as_array()
        .expect("compact windows");
    assert_eq!(
        compact_windows.len(),
        1,
        "window filter bounds the capture to one window: {compact_capture}"
    );
    assert_eq!(compact_windows[0]["app_id"], "subject-a");
    assert_eq!(compact_windows[0]["elements"], json!([]));
    assert_eq!(compact_windows[0]["elements_omitted"], true);
    assert_eq!(compact_capture["a11y"]["enabled"], false);

    let pretty_result = bridge.tool_result(json!({
        "action": "capture",
        "elements": false,
        "window": "subject-b",
        "pretty": true
    }));
    let pretty_text = pretty_result["content"][0]["text"]
        .as_str()
        .expect("pretty text");
    assert!(
        pretty_text.contains('\n') && pretty_text.contains("  \"ok\""),
        "pretty=true opts into indented JSON: {pretty_text}"
    );
    let pretty_capture: Value =
        serde_json::from_str(pretty_text).expect("pretty capture JSON parses");
    let pretty_windows = pretty_capture["windows"]
        .as_array()
        .expect("pretty windows");
    assert_eq!(pretty_windows.len(), 1);
    assert_eq!(pretty_windows[0]["app_id"], "subject-b");

    // ---- fused capture: snapshot_id, focused view, per-window tokens, rect/pid
    let capture = bridge.tool(json!({"action": "capture"}));
    assert_eq!(capture["ok"], true, "{capture}");
    assert_eq!(capture["full"], true, "{capture}");
    assert_eq!(capture["delta"], false, "{capture}");
    assert_eq!(capture["focused"], 0, "{capture}");
    let snapshot1 = capture["snapshot_id"]
        .as_str()
        .expect("snapshot_id")
        .to_owned();
    assert!(
        snapshot1.len() == 9
            && snapshot1.starts_with('s')
            && snapshot1[1..].bytes().all(|b| b.is_ascii_hexdigit()),
        "snapshot_id shape: {snapshot1}"
    );
    let windows = capture["windows"].as_array().expect("windows");
    assert_eq!(windows.len(), 2, "{capture}");
    let win_a = windows
        .iter()
        .find(|window| window["app_id"] == "subject-a")
        .expect("subject-a in capture");
    let win_b = windows
        .iter()
        .find(|window| window["app_id"] == "subject-b")
        .expect("subject-b in capture");
    assert_eq!(win_a["id"], id_a);
    assert_eq!(
        win_a["rect"],
        json!({"x": 100, "y": 100, "width": 300, "height": 200})
    );
    assert_eq!(
        win_b["rect"],
        json!({"x": 600, "y": 100, "width": 300, "height": 200})
    );
    assert_eq!(
        win_a["pid"],
        std::process::id(),
        "trusted pid on view.added: {win_a}"
    );
    assert_eq!(win_a["focused"], false);
    let token_b = win_b["token"].as_str().expect("token_b").to_owned();
    assert_eq!(token_b, format!("{snapshot1}:{id_b}"));
    assert_eq!(
        socket_fds(bridge.pid()),
        1,
        "capture must open exactly one control-socket connection"
    );
    assert_eq!(
        child_processes(bridge.pid()),
        0,
        "capture is in-process on the bridge's one socket; no `viewport msg` spawn"
    );
    eprintln!("TRANSCRIPT capture: {capture}");

    // ---- one call: token click + capture_after diff, verified by focus change
    let click = bridge.tool(json!({
        "action": "click",
        "token": token_b,
        "capture_after": true
    }));
    assert_eq!(click["ok"], true, "{click}");
    assert_eq!(click["target_id"], id_b);
    assert_eq!(
        click["effect"],
        "confirmed",
        "after-capture must verify focus: {click}\nlog:\n{}",
        compositor.log()
    );
    let after = &click["after_capture"];
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(
        after["full"], false,
        "capture_after is a diff read: {after}"
    );
    assert_eq!(after["delta"], true, "{after}");
    assert_eq!(after["since"], snapshot1);
    assert_eq!(after["focused"], id_b, "{after}");
    let snapshot2 = after["snapshot_id"]
        .as_str()
        .expect("after snapshot")
        .to_owned();
    assert_ne!(snapshot2, snapshot1);
    let token_b2 = after["windows"]
        .as_array()
        .expect("after windows")
        .iter()
        .find(|window| window["app_id"] == "subject-b")
        .expect("subject-b in after_capture")["token"]
        .as_str()
        .expect("fresh token")
        .to_owned();
    assert_eq!(token_b2, format!("{snapshot2}:{id_b}"));
    eprintln!("TRANSCRIPT click+capture_after: {click}");

    // The seat injection really reached the window: left press+release, pointer
    // at the window centre, keyboard focus Enter on subject-b.
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| {
                target.buttons.len() >= 2 && target.keyboard_surface.as_ref() == Some(&surface_b)
            },
        ),
        "the token click did not reach subject-b: buttons={:?} keyboard_surface={:?}",
        target.buttons,
        target.keyboard_surface
    );
    assert!(
        target.buttons.contains(&(272, true)),
        "left press: {:?}",
        target.buttons
    );
    assert!(
        target.buttons.contains(&(272, false)),
        "left release: {:?}",
        target.buttons
    );
    assert_eq!(target.pointer_surface, Some(surface_b.clone()));
    let (px, py) = target.pointer_pos.expect("pointer enter position");
    assert!(
        (px - 150.0).abs() < 0.01 && (py - 100.0).abs() < 0.01,
        "window-local centre should be (150, 100), got ({px}, {py})"
    );
    assert_eq!(
        socket_fds(bridge.pid()),
        1,
        "click + after-capture must reuse the one socket"
    );
    assert_eq!(
        child_processes(bridge.pid()),
        0,
        "click + capture_after must spawn nothing"
    );

    // ---- stale token refused; malformed token is invalid_argument
    let stale = bridge.tool_err(json!({"action": "click", "token": token_b}));
    assert_eq!(stale["code"], "stale_token", "{stale}");
    assert!(
        stale["message"]
            .as_str()
            .expect("message")
            .contains("expired"),
        "{stale}"
    );
    eprintln!("TRANSCRIPT stale refusal: {stale}");
    let bad = bridge.tool_err(json!({"action": "click", "token": "not-a-token"}));
    assert_eq!(bad["code"], "invalid_argument", "{bad}");

    // ---- type/key/scroll/set_value by token, each with a fresh token
    let typed = bridge.tool(json!({
        "action": "type",
        "token": token_b2,
        "text": "a",
        "capture_after": true
    }));
    assert_eq!(typed["ok"], true, "{typed}");
    assert_eq!(typed["chars"], 1);
    assert_eq!(
        typed["effect"], "unverifiable",
        "typing into the already-focused window cannot confirm the action from focus alone: {typed}"
    );
    assert_eq!(typed["focus"]["verdict"], "already_focused", "{typed}");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| target.keys.iter().any(|(_, pressed)| *pressed),
        ),
        "the typed key did not reach subject-b: {:?}",
        target.keys
    );
    assert!(
        target.keys.iter().any(|(_, pressed)| !*pressed),
        "the typed key was never released: {:?}",
        target.keys
    );
    let typed_after = &typed["after_capture"];
    assert_eq!(typed_after["ok"], true, "{typed}");
    assert_eq!(typed_after["full"], false, "{typed}");
    assert_eq!(typed_after["delta"], true, "{typed}");
    assert_eq!(
        typed_after["windows"]
            .as_array()
            .expect("type after windows")
            .len(),
        0,
        "an unchanged window is omitted from a delta capture: {typed}"
    );
    let token_b3 = format!(
        "{}:{id_b}",
        typed_after["snapshot_id"]
            .as_str()
            .expect("type after snapshot_id")
    );

    let scrolled = bridge.tool(json!({
        "action": "scroll",
        "token": token_b3,
        "dx": 1,
        "dy": -2,
        "capture_after": true
    }));
    assert_eq!(scrolled["ok"], true, "{scrolled}");
    assert_eq!(
        scrolled["effect"], "unverifiable",
        "a wheel turn is not confirmable from window metadata: {scrolled}"
    );
    assert_eq!(scrolled["after_capture"]["full"], false, "{scrolled}");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| target.axes.iter().any(|(axis, _)| axis == "vertical")
                && target.axes.iter().any(|(axis, _)| axis == "horizontal"),
        ),
        "the wheel turn did not reach subject-b: {:?}",
        target.axes
    );
    assert!(
        target.axes.iter().all(|(_, value)| value.is_finite()),
        "non-finite axis value: {:?}",
        target.axes
    );
    let scrolled_after = &scrolled["after_capture"];
    assert_eq!(
        scrolled_after["windows"]
            .as_array()
            .expect("scroll after windows")
            .len(),
        0,
        "an unchanged window is omitted from a delta capture: {scrolled}"
    );
    let token_b4 = format!(
        "{}:{id_b}",
        scrolled_after["snapshot_id"]
            .as_str()
            .expect("scroll after snapshot_id")
    );

    let key_result = bridge.tool(json!({
        "action": "key",
        "token": token_b4,
        "key": "ctrl+shift+a",
        "capture_after": true
    }));
    assert_eq!(key_result["ok"], true, "{key_result}");
    assert_eq!(key_result["key"], "ctrl+shift+a");
    assert_eq!(
        key_result["effect"], "unverifiable",
        "an already-focused key action is not focus-confirmed: {key_result}"
    );
    assert_eq!(
        key_result["focus"]["verdict"], "already_focused",
        "{key_result}"
    );
    let key_after = &key_result["after_capture"];
    assert_eq!(
        key_after["windows"]
            .as_array()
            .expect("key after windows")
            .len(),
        0,
        "an unchanged window is omitted from a delta capture: {key_result}"
    );
    let token_b5 = format!(
        "{}:{id_b}",
        key_after["snapshot_id"]
            .as_str()
            .expect("key after snapshot_id")
    );

    let set = bridge.tool(json!({
        "action": "set_value",
        "token": token_b5,
        "value": "hi",
        "capture_after": true
    }));
    assert_eq!(set["ok"], true, "{set}");
    assert!(
        set["stub"].as_str().expect("stub note").contains("AT-SPI"),
        "{set}"
    );
    assert_eq!(
        set["effect"], "unverifiable",
        "set_value on the already-focused window is not focus-confirmed: {set}"
    );
    assert_eq!(set["focus"]["verdict"], "already_focused", "{set}");
    assert_eq!(set["after_capture"]["focused"], id_b, "{set}");
    assert_eq!(
        socket_fds(bridge.pid()),
        1,
        "one socket after every action kind"
    );

    // ---- since diff read after a layout move, with unknown since refused
    let base = bridge.tool(json!({"action": "capture"}));
    let base_id = base["snapshot_id"]
        .as_str()
        .expect("base snapshot")
        .to_owned();
    assert_eq!(base["full"], true, "{base}");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id_a},"x":140,"y":160,"width":300,"height":200}}"#
    ));
    wait_for_rect(&mut ipc, id_a, 140, 160);
    let diff = bridge.tool(json!({"action": "capture", "since": base_id}));
    assert_eq!(diff["ok"], true, "{diff}");
    assert_eq!(diff["full"], false, "diff read after the move: {diff}");
    assert_eq!(diff["delta"], true, "{diff}");
    assert_eq!(diff["since"], base_id);
    assert!(
        diff["changed"]
            .as_array()
            .expect("changed ids")
            .iter()
            .any(|id| id.as_u64() == Some(id_a)),
        "moved window must be in changed: {diff}"
    );
    let diff_windows = diff["windows"].as_array().expect("diff windows");
    assert_eq!(
        diff_windows.len(),
        1,
        "a delta capture emits only changed windows: {diff}"
    );
    assert_eq!(diff_windows[0]["app_id"], "subject-a");
    let moved_a = diff_windows
        .iter()
        .find(|window| window["app_id"] == "subject-a")
        .expect("subject-a in diff");
    assert_eq!(
        moved_a["rect"],
        json!({"x": 140, "y": 160, "width": 300, "height": 200})
    );
    let stale_since = bridge.tool_err(json!({"action": "capture", "since": "sdeadbeef"}));
    assert_eq!(stale_since["code"], "stale_snapshot", "{stale_since}");

    // ---- capture_after modes: summary (metadata only), full, explicit diff
    let mode_base = bridge.tool(json!({"action": "capture"}));
    let mode_base_id = mode_base["snapshot_id"]
        .as_str()
        .expect("mode base snapshot")
        .to_owned();
    let token_a_mode = mode_base["windows"]
        .as_array()
        .expect("mode base windows")
        .iter()
        .find(|window| window["app_id"] == "subject-a")
        .expect("subject-a in mode base")["token"]
        .as_str()
        .expect("token_a_mode")
        .to_owned();
    let summary_click = bridge.tool(json!({
        "action": "click",
        "token": token_a_mode,
        "capture_after": "summary"
    }));
    assert_eq!(summary_click["ok"], true, "{summary_click}");
    assert_eq!(summary_click["effect"], "confirmed", "{summary_click}");
    let summary_after = &summary_click["after_capture"];
    assert_eq!(summary_after["ok"], true, "{summary_after}");
    assert_eq!(summary_after["summary"], true, "{summary_after}");
    assert_eq!(summary_after["full"], false, "{summary_after}");
    assert_eq!(summary_after["delta"], true, "{summary_after}");
    assert_eq!(summary_after["since"], mode_base_id, "{summary_after}");
    assert_eq!(summary_after["focused"], id_a, "{summary_after}");
    let summary_windows = summary_after["windows"]
        .as_array()
        .expect("summary windows");
    assert!(
        summary_windows
            .iter()
            .any(|window| window["app_id"] == "subject-a"),
        "focus change is in the summary delta: {summary_after}"
    );
    assert!(
        summary_windows
            .iter()
            .all(|window| window.get("elements").is_none()),
        "summary mode embeds no element lists: {summary_after}"
    );
    let summary_snapshot = summary_after["snapshot_id"]
        .as_str()
        .expect("summary snapshot")
        .to_owned();
    let token_b_mode = format!("{summary_snapshot}:{id_b}");

    let full_click = bridge.tool(json!({
        "action": "click",
        "token": token_b_mode,
        "capture_after": "full"
    }));
    assert_eq!(full_click["ok"], true, "{full_click}");
    assert_eq!(full_click["effect"], "confirmed", "{full_click}");
    let full_after = &full_click["after_capture"];
    assert_eq!(full_after["full"], true, "{full_after}");
    assert_eq!(full_after["delta"], false, "{full_after}");
    assert_eq!(
        full_after["windows"]
            .as_array()
            .expect("full windows")
            .len(),
        2,
        "capture_after full embeds every window: {full_after}"
    );
    assert!(
        full_after["windows"]
            .as_array()
            .expect("full windows")
            .iter()
            .all(|window| window.get("elements").is_some()),
        "capture_after full keeps element lists: {full_after}"
    );
    let full_snapshot = full_after["snapshot_id"]
        .as_str()
        .expect("full snapshot")
        .to_owned();
    let token_b_diff = format!("{full_snapshot}:{id_b}");
    let diff_click = bridge.tool(json!({
        "action": "click",
        "token": token_b_diff,
        "capture_after": "diff"
    }));
    assert_eq!(diff_click["ok"], true, "{diff_click}");
    let diff_after = &diff_click["after_capture"];
    assert_eq!(diff_after["full"], false, "{diff_after}");
    assert_eq!(diff_after["delta"], true, "{diff_after}");
    assert_eq!(
        diff_after["windows"]
            .as_array()
            .expect("diff after windows")
            .len(),
        0,
        "capture_after diff omits unchanged windows: {diff_after}"
    );
    let bad_after = bridge.tool_err(json!({
        "action": "click",
        "token": format!("{}:{id_b}", diff_after["snapshot_id"].as_str().expect("diff snapshot")),
        "capture_after": "everything"
    }));
    assert_eq!(bad_after["code"], "invalid_argument", "{bad_after}");

    // ---- wait_for on the subscribe stream: one match and one timeout
    ipc.send(&format!(r#"{{"type":"view.focus","id":{id_a}}}"#));
    let waited = bridge.tool(json!({
        "action": "wait_for",
        "events": ["view.focused"],
        "id": id_a,
        "timeout_ms": 3000
    }));
    assert_eq!(waited["ok"], true, "{waited}");
    assert_eq!(waited["matched"], true, "{waited}");
    assert_eq!(waited["event"]["type"], "view.focused");
    assert_eq!(waited["event"]["id"], id_a);
    let timed_out = bridge.tool(json!({
        "action": "wait_for",
        "events": ["view.props"],
        "timeout_ms": 120
    }));
    assert_eq!(timed_out["ok"], true, "{timed_out}");
    assert_eq!(timed_out["matched"], false, "{timed_out}");
    assert_eq!(timed_out["timeout"], true, "{timed_out}");
    let clamped = bridge.tool_err(json!({
        "action": "wait_for",
        "events": ["view.props"],
        "timeout_ms": 60001
    }));
    assert_eq!(clamped["code"], "invalid_argument", "{clamped}");
    assert!(
        clamped["message"]
            .as_str()
            .expect("message")
            .contains("60000"),
        "{clamped}"
    );

    // ---- run_steps: batch by token, stop at first failure, one trailing diff
    let batch_base = bridge.tool(json!({"action": "capture"}));
    let batch_id = batch_base["snapshot_id"]
        .as_str()
        .expect("batch snapshot")
        .to_owned();
    let token_a = batch_base["windows"]
        .as_array()
        .expect("batch windows")
        .iter()
        .find(|window| window["app_id"] == "subject-a")
        .expect("subject-a in batch")["token"]
        .as_str()
        .expect("token_a")
        .to_owned();
    let run = bridge.tool(json!({
        "action": "run_steps",
        "steps": [
            {"action": "click", "token": token_a},
            {"action": "type", "text": "hi"},
            {"action": "key", "key": "Return"}
        ]
    }));
    assert_eq!(run["ok"], true, "{run}");
    assert_eq!(run["completed"], 3, "{run}");
    assert_eq!(run["steps"].as_array().expect("steps").len(), 3);
    let observe = &run["observe"];
    assert_eq!(observe["ok"], true, "{observe}");
    assert_eq!(
        observe["full"], false,
        "trailing observe is a diff read: {observe}"
    );
    assert_eq!(observe["delta"], true, "{observe}");
    assert_eq!(observe["since"], batch_id);
    assert_eq!(
        observe["focused"], id_a,
        "clicking subject-a in the batch must focus it: {observe}"
    );
    assert_eq!(
        observe["windows"]
            .as_array()
            .expect("observe windows")
            .len(),
        0,
        "a batch that only moves focus already settled in the base snapshot omits unchanged windows: {observe}"
    );

    let batch_base2 = bridge.tool(json!({"action": "capture"}));
    let expired_token = batch_base2["windows"]
        .as_array()
        .expect("batch windows")
        .iter()
        .find(|window| window["app_id"] == "subject-a")
        .expect("subject-a")["token"]
        .as_str()
        .expect("expired token")
        .to_owned();
    let _expire = bridge.tool(json!({"action": "capture"}));
    let run_failed = bridge.tool_result(json!({
        "action": "run_steps",
        "steps": [
            {"action": "click", "token": expired_token},
            {"action": "type", "text": "never-steps-run"}
        ]
    }));
    assert_eq!(run_failed["isError"], true, "{run_failed}");
    let failed_json: Value = serde_json::from_str(
        run_failed["content"][0]["text"]
            .as_str()
            .expect("failed text"),
    )
    .expect("failed JSON");
    assert_eq!(failed_json["ok"], false, "{failed_json}");
    assert_eq!(failed_json["failed_step"], 0, "{failed_json}");
    assert_eq!(failed_json["code"], "stale_token", "{failed_json}");
    assert_eq!(
        failed_json["steps"].as_array().expect("failed steps").len(),
        1,
        "must stop at the first failure: {failed_json}"
    );
    assert_eq!(failed_json["steps"][0]["action"], "click");
    assert_eq!(
        failed_json["observe"]["ok"], true,
        "the trailing diff observe still runs: {failed_json}"
    );

    let too_many: Vec<Value> = (0..65)
        .map(|_| json!({"action": "type", "text": "a"}))
        .collect();
    let too_many_err = bridge.tool_err(json!({"action": "run_steps", "steps": too_many}));
    assert_eq!(too_many_err["code"], "invalid_argument", "{too_many_err}");

    // ---- selector conflicts are refused instead of silently ignored
    let selector_base = bridge.tool(json!({"action": "capture"}));
    let selector_snapshot = selector_base["snapshot_id"]
        .as_str()
        .expect("selector snapshot");
    let selector_token = selector_base["windows"]
        .as_array()
        .expect("selector windows")
        .iter()
        .find(|window| window["id"].as_u64() == Some(id_b))
        .expect("subject-b in selector capture")["token"]
        .as_str()
        .expect("selector token")
        .to_owned();
    let selector_element = format!("{selector_snapshot}:{id_b}:e0");
    for (label, args) in [
        (
            "scroll token+x/y",
            json!({"action": "scroll", "token": selector_token.as_str(), "x": 1, "y": 2, "dx": 1}),
        ),
        (
            "move token",
            json!({"action": "move", "token": selector_token.as_str(), "x": 1, "y": 2}),
        ),
        (
            "string element + token",
            json!({"action": "click", "element": selector_element.as_str(), "token": selector_token.as_str()}),
        ),
        (
            "key element",
            json!({"action": "key", "key": "Return", "element": selector_element.as_str()}),
        ),
        (
            "scroll element",
            json!({"action": "scroll", "element": 0, "token": selector_token.as_str(), "dx": 1}),
        ),
        (
            "move element",
            json!({"action": "move", "x": 1, "y": 2, "element": 0, "token": selector_token.as_str()}),
        ),
        (
            "element + button",
            json!({"action": "click", "element": 0, "token": selector_token.as_str(), "button": "left"}),
        ),
        (
            "element + x",
            json!({"action": "type", "element": 0, "token": selector_token.as_str(), "text": "hi", "x": 1}),
        ),
    ] {
        let error = bridge.tool_err(args);
        assert_eq!(error["code"], "invalid_argument", "{label}: {error}");
    }

    // ---- run_steps pre-validates every step before executing any
    let validation_base = bridge.tool(json!({"action": "capture"}));
    let validation_focus = validation_base["focused"]
        .as_u64()
        .expect("validation focused");
    let validation_windows = validation_base["windows"]
        .as_array()
        .expect("validation windows");
    let other = validation_windows
        .iter()
        .find(|window| window["id"].as_u64() != Some(validation_focus))
        .expect("window outside focus");
    let other_token = other["token"].as_str().expect("other token").to_owned();
    for (label, args, expected_code) in [
        (
            "malformed later step",
            json!({
                "action": "run_steps",
                "steps": [
                    {"action": "click", "token": other_token.as_str()},
                    {"action": "type"}
                ]
            }),
            "invalid_argument",
        ),
        (
            "unsupported later step",
            json!({
                "action": "run_steps",
                "steps": [
                    {"action": "click", "token": other_token.as_str()},
                    {"action": "screenshot"}
                ]
            }),
            "unsupported_action",
        ),
        (
            "selector conflict later step",
            json!({
                "action": "run_steps",
                "steps": [
                    {"action": "click", "token": other_token.as_str()},
                    {"action": "move", "token": other_token.as_str(), "x": 1, "y": 1}
                ]
            }),
            "invalid_argument",
        ),
        (
            "step capture_after rejected",
            json!({
                "action": "run_steps",
                "steps": [
                    {"action": "click", "token": other_token.as_str(), "capture_after": true}
                ]
            }),
            "invalid_argument",
        ),
    ] {
        let error = bridge.tool_err(args);
        assert_eq!(error["code"], expected_code, "{label}: {error}");
    }
    let validation_after = bridge.tool(json!({"action": "capture"}));
    assert_eq!(
        validation_after["focused"], validation_focus,
        "a later invalid step must not let earlier steps execute: {validation_after}"
    );

    // ---- tokenless pixel click resolves and focuses the window under (x, y)
    let pixel_base = bridge.tool(json!({"action": "capture"}));
    let pixel_focus = pixel_base["focused"].as_u64().expect("pixel focus");
    let pixel_window = pixel_base["windows"]
        .as_array()
        .expect("pixel windows")
        .iter()
        .find(|window| window["id"].as_u64() != Some(pixel_focus))
        .expect("pixel target");
    let pixel_id = pixel_window["id"].as_u64().expect("pixel target id");
    let pixel_x = pixel_window["rect"]["x"].as_f64().expect("rect x") + 25.0;
    let pixel_y = pixel_window["rect"]["y"].as_f64().expect("rect y") + 30.0;
    let pixel_click = bridge.tool(json!({
        "action": "click",
        "x": pixel_x,
        "y": pixel_y,
        "capture_after": true
    }));
    assert_eq!(pixel_click["ok"], true, "{pixel_click}");
    assert_eq!(pixel_click["path"], "pixel", "{pixel_click}");
    assert_eq!(pixel_click["target_id"], pixel_id, "{pixel_click}");
    assert_eq!(pixel_click["effect"], "confirmed", "{pixel_click}");
    assert_eq!(pixel_click["focus"]["verdict"], "changed", "{pixel_click}");
    assert_eq!(
        pixel_click["after_capture"]["focused"], pixel_id,
        "{pixel_click}"
    );
    let expected_surface = if pixel_id == id_a {
        target
            .windows
            .iter()
            .find(|window| window.app_id == "subject-a")
            .expect("subject-a surface")
            .surface
            .id()
    } else {
        surface_b
    };
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| target.keyboard_surface.as_ref() == Some(&expected_surface)
                && target.pointer_surface.as_ref() == Some(&expected_surface)
        ),
        "pixel click did not focus and land on window {pixel_id}: keyboard={:?} pointer={:?}",
        target.keyboard_surface,
        target.pointer_surface
    );
    // Tokenless type now reaches the window the pixel click focused.
    let keys_before = target.keys.len();
    let focused_typed = bridge.tool(json!({"action": "type", "text": "q"}));
    assert_eq!(focused_typed["ok"], true, "{focused_typed}");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| target.keys.len() > keys_before
                && target.keyboard_surface.as_ref() == Some(&expected_surface)
        ),
        "tokenless typing did not reach the pixel-clicked window: keys={:?} keyboard={:?}",
        target.keys,
        target.keyboard_surface
    );

    // ---- locked session: structured refusal, reads still answered
    ipc.send(r#"{"type":"session.lock"}"#);
    let _lock = ipc.expect("session.lock");
    let latest = bridge.tool(json!({"action": "capture"}));
    assert_eq!(
        latest["ok"], true,
        "reads still work while locked: {latest}"
    );
    let locked_click = bridge.tool_err(json!({"action": "click", "x": 10, "y": 10}));
    assert_eq!(locked_click["code"], "session_locked", "{locked_click}");
    let locked_type = bridge.tool_err(json!({"action": "type", "text": "x"}));
    assert_eq!(locked_type["code"], "session_locked", "{locked_type}");
    let locked_key = bridge.tool_err(json!({"action": "key", "key": "Return"}));
    assert_eq!(locked_key["code"], "session_locked", "{locked_key}");
    let locked_window_token = latest["windows"][0]["token"]
        .as_str()
        .expect("a window token while locked")
        .to_owned();
    let locked_set_value = bridge.tool_err(json!({
        "action": "set_value",
        "token": locked_window_token,
        "value": "x"
    }));
    assert_eq!(
        locked_set_value["code"], "session_locked",
        "{locked_set_value}"
    );
    assert_eq!(
        socket_fds(bridge.pid()),
        1,
        "one control socket for the whole session"
    );
    let _ = std::fs::remove_file(&grim);
}

#[test]
fn locked_session_refuses_synthetic_input_and_unmappable_keysym_errors() {
    let compositor = Compositor::builder("mcp-lock-safety")
        .prefix("viewport-mcp-lock-safety")
        .no_shell()
        .start();
    let mut ipc = compositor.connect();

    // The authoritative lock query answers for a connection that never saw a
    // session.lock edge.
    ipc.send(r#"{"type":"session.lock.query"}"#);
    let state = ipc.expect("session.lock.state");
    assert_eq!(state["locked"], false, "{state}");

    // A keysym no key in the active layout produces is a compositor error,
    // not ok with no key injected.
    ipc.send(r#"{"type":"osk.key","keysym":268435456,"pressed":true}"#);
    let error = ipc.expect("error");
    assert_eq!(error["context"], "osk.key", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("no key in the active keyboard layout produces keysym"),
        "{error}"
    );

    // Lock the session and confirm the authoritative query reports it.
    ipc.send(r#"{"type":"session.lock"}"#);
    let _lock = ipc.expect("session.lock");
    ipc.send(r#"{"type":"session.lock.query"}"#);
    let state = ipc.expect("session.lock.state");
    assert_eq!(state["locked"], true, "{state}");

    // Every synthetic input path — including the on-screen keyboard route
    // MCP type/key/set_value use — is refused with a structured error from a
    // non-shell control-socket client.
    for (message, context) in [
        (
            r#"{"type":"input.key","keycode":30,"pressed":true}"#,
            "input.key",
        ),
        (r#"{"type":"input.pointer","x":1,"y":2}"#, "input.pointer"),
        (
            r#"{"type":"input.button","button":272,"pressed":true}"#,
            "input.button",
        ),
        (r#"{"type":"input.scroll","dx":0,"dy":1}"#, "input.scroll"),
        (
            r#"{"type":"osk.key","keysym":97,"pressed":true}"#,
            "osk.key",
        ),
    ] {
        ipc.send(message);
        let error = ipc.expect("error");
        assert_eq!(error["context"], context, "{error}");
        assert!(
            error["message"]
                .as_str()
                .unwrap_or_default()
                .contains("the session is locked"),
            "{error}"
        );
    }
}

#[test]
fn bridge_click_uses_window_local_offsets_or_layout_pixels() {
    let compositor = Compositor::builder("mcp-click")
        .prefix("viewport-mcp-click")
        .no_shell()
        .start();
    let mut ipc = compositor.connect();
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");
    let connection = open_connection(&compositor, &display);
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut target = Target::default();
    queue.roundtrip(&mut target).expect("globals");
    make_window(&mut target, &mut queue, "click-target", 300, 200);
    let id = view_id_for(&mut ipc, "click-target");
    let surface = target
        .windows
        .iter()
        .find(|window| window.app_id == "click-target")
        .expect("click-target window")
        .surface
        .id();
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":100,"y":100,"width":300,"height":200}}"#
    ));
    wait_for_rect(&mut ipc, id, 100, 100);

    let grim = stub_grim("click");
    let mut bridge = BridgeClient::start(&compositor.socket, &grim);
    let init = bridge.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "mcp-click-test", "version": "1"}
        }),
    );
    assert_eq!(init["serverInfo"]["name"], "viewport", "{init}");
    bridge.notify("notifications/initialized");

    let capture = bridge.tool(json!({ "action": "capture" }));
    assert_eq!(capture["ok"], true, "{capture}");
    let window = capture["windows"]
        .as_array()
        .expect("windows")
        .iter()
        .find(|window| window["app_id"] == "click-target")
        .expect("click-target in capture");
    assert_eq!(
        window["rect"],
        json!({"x": 100, "y": 100, "width": 300, "height": 200})
    );
    let token = window["token"].as_str().expect("window token").to_owned();

    // ---- token + x/y: window-local offset from the placed rect's top-left.
    // The window is focused press-free first, then clicked at rect + offset.
    let local = bridge.tool(json!({
        "action": "click",
        "token": token,
        "x": 40,
        "y": 170
    }));
    assert_eq!(local["ok"], true, "{local}");
    assert_eq!(local["action"], "click");
    assert_eq!(local["path"], "foreground");
    assert_eq!(local["x"].as_f64(), Some(140.0), "{local}");
    assert_eq!(local["y"].as_f64(), Some(270.0), "{local}");
    assert_eq!(local["target_id"], id, "{local}");
    assert_eq!(local["token"].as_str(), Some(token.as_str()), "{local}");
    assert_eq!(local["button"], 272, "{local}");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| target.buttons.len() >= 2
                && target.keyboard_surface.as_ref() == Some(&surface)
        ),
        "the token+x/y click did not reach click-target: buttons={:?} keyboard_surface={:?}",
        target.buttons,
        target.keyboard_surface
    );
    let (px, py) = target.pointer_pos.expect("pointer enter position");
    assert!(
        (px - 40.0).abs() < 0.01 && (py - 170.0).abs() < 0.01,
        "window-local click should land at (40, 170), got ({px}, {py})"
    );
    assert!(
        target.buttons.contains(&(272, true)),
        "{:?}",
        target.buttons
    );
    assert!(
        target.buttons.contains(&(272, false)),
        "{:?}",
        target.buttons
    );
    eprintln!("TRANSCRIPT click(token+x/y): {local}");

    // ---- token without x/y: keeps the historical centre click.
    let centered = bridge.tool(json!({ "action": "click", "token": token }));
    assert_eq!(centered["ok"], true, "{centered}");
    assert_eq!(centered["path"], "foreground");
    assert_eq!(centered["x"].as_f64(), Some(250.0), "{centered}");
    assert_eq!(centered["y"].as_f64(), Some(200.0), "{centered}");
    assert_eq!(centered["target_id"], id, "{centered}");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| target.buttons.len() >= 4
        ),
        "the token-only click did not reach click-target: {:?}",
        target.buttons
    );
    let (px, py) = target.pointer_pos.expect("pointer position");
    assert!(
        (px - 150.0).abs() < 0.01 && (py - 100.0).abs() < 0.01,
        "token-only click should land at the window centre (150, 100), got ({px}, {py})"
    );

    // ---- tokenless x/y: raw layout pixels; focuses the view under the point.
    let pixel = bridge.tool(json!({ "action": "click", "x": 350, "y": 250 }));
    assert_eq!(pixel["ok"], true, "{pixel}");
    assert_eq!(pixel["path"], "pixel", "{pixel}");
    assert_eq!(pixel["x"].as_f64(), Some(350.0), "{pixel}");
    assert_eq!(pixel["y"].as_f64(), Some(250.0), "{pixel}");
    assert_eq!(pixel["target_id"], id, "{pixel}");
    assert!(pixel.get("token").is_none(), "{pixel}");
    assert!(
        wait_until(
            &connection,
            &mut queue,
            &mut target,
            Duration::from_secs(5),
            |target| target.buttons.len() >= 6
        ),
        "the tokenless pixel click did not reach click-target: {:?}",
        target.buttons
    );
    let (px, py) = target.pointer_pos.expect("pointer position");
    assert!(
        (px - 250.0).abs() < 0.01 && (py - 150.0).abs() < 0.01,
        "layout click (350, 250) should land at window-local (250, 150), got ({px}, {py})"
    );

    // ---- invalid token offsets refuse cleanly instead of centring.
    let one_coord = bridge.tool_err(json!({
        "action": "click",
        "token": token,
        "x": 40
    }));
    assert_eq!(one_coord["code"], "invalid_argument", "{one_coord}");
    assert!(
        one_coord["message"]
            .as_str()
            .expect("message")
            .contains("both x and y"),
        "{one_coord}"
    );
    let out_of_bounds = bridge.tool_err(json!({
        "action": "click",
        "token": token,
        "x": 675,
        "y": 1366
    }));
    assert_eq!(out_of_bounds["code"], "invalid_argument", "{out_of_bounds}");
    assert!(
        out_of_bounds["message"]
            .as_str()
            .expect("message")
            .contains("outside window"),
        "{out_of_bounds}"
    );
    let edge = bridge.tool_err(json!({
        "action": "click",
        "token": token,
        "x": 300,
        "y": 0
    }));
    assert_eq!(edge["code"], "invalid_argument", "{edge}");
    std::thread::sleep(Duration::from_millis(100));
    assert!(pump(&connection, &mut queue, &mut target));
    assert_eq!(
        target.buttons.len(),
        6,
        "refused token offsets must not inject buttons: {:?}",
        target.buttons
    );
    let _ = std::fs::remove_file(&grim);
}

#[test]
fn screenshot_is_the_documented_grim_fallback_and_opens_no_control_socket() {
    let grim = stub_grim("shot");
    let missing_socket = PathBuf::from(format!(
        "/tmp/viewport-mcp-no-such-{}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&missing_socket);
    let mut bridge = BridgeClient::start(&missing_socket, &grim);
    let init = bridge.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert_eq!(init["serverInfo"]["name"], "viewport");

    let result = bridge.tool_result(json!({"action": "screenshot"}));
    let content = result["content"].as_array().expect("content array");
    assert_eq!(content.len(), 2, "{result}");
    let meta: Value =
        serde_json::from_str(content[0]["text"].as_str().expect("meta text")).expect("meta JSON");
    assert_eq!(meta["ok"], true, "{meta}");
    assert_eq!(meta["action"], "screenshot");
    assert_eq!(meta["via"], "grim");
    assert_eq!(meta["bytes"], 14);
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    assert_eq!(content[1]["data"], "c3R1Yi1wbmctYnl0ZXM=");
    assert_eq!(
        socket_fds(bridge.pid()),
        0,
        "screenshot must not open a control socket (it did not even connect)"
    );
    assert_eq!(
        child_processes(bridge.pid()),
        0,
        "grim has exited before screenshot returns; no control children are spawned"
    );

    // Capture with no compositor is a structured code, not a hang.
    let unavailable = bridge.tool_err(json!({"action": "capture"}));
    assert_eq!(
        unavailable["code"], "compositor_unavailable",
        "{unavailable}"
    );
    let _ = std::fs::remove_file(&grim);
}

#[test]
fn screenshot_selects_output_and_relative_scale_without_a_control_socket() {
    let (grim, log) = recording_stub_grim("select");
    let missing_socket = PathBuf::from(format!(
        "/tmp/viewport-mcp-no-such-select-{}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&missing_socket);
    let mut bridge = BridgeClient::start(&missing_socket, &grim);
    let init = bridge.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert_eq!(init["serverInfo"]["name"], "viewport");

    let tools = bridge.request("tools/list", json!({}));
    let properties = &tools["tools"][0]["inputSchema"]["properties"];
    for key in ["output", "window", "scale"] {
        assert!(
            properties.get(key).is_some(),
            "screenshot parameter `{key}` missing from schema: {properties}"
        );
    }

    let result = bridge.tool_result(json!({
        "action": "screenshot", "output": "DP-2", "scale": 0.5
    }));
    assert!(result.get("isError").is_none(), "{result}");
    let content = result["content"].as_array().expect("content array");
    assert_eq!(content.len(), 2, "{result}");
    let meta: Value =
        serde_json::from_str(content[0]["text"].as_str().expect("meta text")).expect("meta JSON");
    assert_eq!(meta["ok"], true, "{meta}");
    assert_eq!(meta["output"], "DP-2");
    assert_eq!(meta["scale"], 0.5);
    let args = recorded_grim_args(&log);
    assert!(
        args.windows(2).any(|pair| pair == ["-o", "DP-2"]),
        "expected grim -o DP-2, got {args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["-s", "0.5"]),
        "expected grim -s 0.5, got {args:?}"
    );
    assert!(
        !args.contains(&"-g".to_owned()),
        "output capture must not add a geometry: {args:?}"
    );
    assert_eq!(
        socket_fds(bridge.pid()),
        0,
        "screenshot selection must not open a control socket"
    );

    // `screen` is accepted as an alias; scale absent means no -s flag.
    let alias = bridge.tool_result(json!({"action": "screenshot", "screen": "HDMI-A-1"}));
    assert!(alias.get("isError").is_none(), "{alias}");
    let alias_meta: Value =
        serde_json::from_str(alias["content"][0]["text"].as_str().expect("alias meta"))
            .expect("alias meta JSON");
    assert_eq!(alias_meta["output"], "HDMI-A-1");
    assert!(alias_meta.get("scale").is_none(), "{alias_meta}");
    let args = recorded_grim_args(&log);
    assert!(
        args.windows(2).any(|pair| pair == ["-o", "HDMI-A-1"]),
        "expected grim -o HDMI-A-1, got {args:?}"
    );
    assert!(
        !args.contains(&"-s".to_owned()),
        "no scale means no grim -s: {args:?}"
    );

    // 1.0 is the unscaled capture: reported, but no grim -s flag is needed.
    let full = bridge.tool_result(json!({"action": "screenshot", "scale": 1.0}));
    assert!(full.get("isError").is_none(), "{full}");
    let full_meta: Value =
        serde_json::from_str(full["content"][0]["text"].as_str().expect("full meta"))
            .expect("full meta JSON");
    assert_eq!(full_meta["scale"], 1.0);
    let args = recorded_grim_args(&log);
    assert!(
        !args.contains(&"-s".to_owned()),
        "scale 1.0 must not pass grim -s: {args:?}"
    );
    assert_eq!(socket_fds(bridge.pid()), 0, "still no control socket");

    // Invalid selections are refused before grim is spawned.
    for bad in [json!(0), json!(-0.25), json!(1.5), json!("0.5")] {
        let error = bridge.tool_err(json!({"action": "screenshot", "scale": bad}));
        assert_eq!(error["code"], "invalid_argument", "{error}");
    }
    let empty_output = bridge.tool_err(json!({"action": "screenshot", "output": "  "}));
    assert_eq!(empty_output["code"], "invalid_argument", "{empty_output}");
    let conflicting = bridge.tool_err(json!({
        "action": "screenshot", "output": "DP-1", "window": "s00000000:1"
    }));
    assert_eq!(conflicting["code"], "invalid_argument", "{conflicting}");

    // A window selector needs a capture; with none it is stale_token, and it
    // still must not connect to discover that.
    let no_capture = bridge.tool_err(json!({"action": "screenshot", "window": "s00000000:1"}));
    assert_eq!(no_capture["code"], "stale_token", "{no_capture}");
    assert_eq!(
        socket_fds(bridge.pid()),
        0,
        "window selector with no capture must not open a control socket"
    );

    let _ = std::fs::remove_file(&grim);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn screenshot_crops_to_a_captured_window_selected_by_token_or_id() {
    let compositor = Compositor::builder("mcp-screenshot-window")
        .prefix("viewport-mcp-shot")
        .no_shell()
        .start();
    let mut ipc = compositor.connect();
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");
    let connection = open_connection(&compositor, &display);
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut target = Target::default();
    queue.roundtrip(&mut target).expect("globals");
    make_window(&mut target, &mut queue, "shot-a", 300, 200);
    make_window(&mut target, &mut queue, "shot-b", 300, 200);
    let id_a = view_id_for(&mut ipc, "shot-a");
    let id_b = view_id_for(&mut ipc, "shot-b");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id_a},"x":100,"y":100,"width":300,"height":200}}"#
    ));
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id_b},"x":600,"y":100,"width":300,"height":200}}"#
    ));
    wait_for_rect(&mut ipc, id_a, 100, 100);
    wait_for_rect(&mut ipc, id_b, 600, 100);

    let (grim, log) = recording_stub_grim("window");
    let mut bridge = BridgeClient::start(&compositor.socket, &grim);
    let init = bridge.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert_eq!(init["serverInfo"]["name"], "viewport");

    let capture = bridge.tool(json!({"action": "capture"}));
    let windows = capture["windows"].as_array().expect("capture windows");
    let win_a = windows
        .iter()
        .find(|window| window["app_id"] == "shot-a")
        .expect("shot-a in capture");
    let win_b = windows
        .iter()
        .find(|window| window["app_id"] == "shot-b")
        .expect("shot-b in capture");
    let token_a = win_a["token"].as_str().expect("token a").to_owned();
    assert_eq!(win_a["rect"]["x"], 100, "{win_a}");
    assert_eq!(win_a["rect"]["y"], 100, "{win_a}");
    assert_eq!(win_b["rect"]["x"], 600, "{win_b}");

    // By window token, plus a relative scale in the same call.
    let by_token = bridge.tool_result(json!({
        "action": "screenshot", "window": token_a, "scale": 0.5
    }));
    assert!(by_token.get("isError").is_none(), "{by_token}");
    let token_meta: Value =
        serde_json::from_str(by_token["content"][0]["text"].as_str().expect("token meta"))
            .expect("token meta JSON");
    assert_eq!(token_meta["window"], id_a, "{token_meta}");
    assert_eq!(token_meta["window_rect"]["x"], 100, "{token_meta}");
    assert_eq!(token_meta["window_rect"]["y"], 100, "{token_meta}");
    assert_eq!(token_meta["scale"], 0.5, "{token_meta}");
    let args = recorded_grim_args(&log);
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-g", "100,100 300x200"]),
        "expected grim geometry for shot-a, got {args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair == ["-s", "0.5"]),
        "expected grim -s 0.5, got {args:?}"
    );

    // By integer window id (no token needed).
    let by_id = bridge.tool_result(json!({"action": "screenshot", "window": id_b}));
    assert!(by_id.get("isError").is_none(), "{by_id}");
    let id_meta: Value =
        serde_json::from_str(by_id["content"][0]["text"].as_str().expect("id meta"))
            .expect("id meta JSON");
    assert_eq!(id_meta["window"], id_b, "{id_meta}");
    assert_eq!(id_meta["window_rect"]["x"], 600, "{id_meta}");
    let args = recorded_grim_args(&log);
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-g", "600,100 300x200"]),
        "expected grim geometry for shot-b, got {args:?}"
    );
    assert!(
        !args.contains(&"-o".to_owned()),
        "window capture must not pass an output: {args:?}"
    );

    // `token` is accepted as an alias for `window`.
    let by_alias = bridge.tool_result(json!({"action": "screenshot", "token": token_a}));
    assert!(by_alias.get("isError").is_none(), "{by_alias}");
    let alias_meta: Value =
        serde_json::from_str(by_alias["content"][0]["text"].as_str().expect("alias meta"))
            .expect("alias meta JSON");
    assert_eq!(alias_meta["window"], id_a, "{alias_meta}");

    // An unknown id names a missing snapshot view.
    let unknown = bridge.tool_err(json!({"action": "screenshot", "window": 999_999}));
    assert_eq!(unknown["code"], "no_such_view", "{unknown}");

    // A newer capture expires the old window token for screenshots too.
    let _newer = bridge.tool(json!({"action": "capture"}));
    let stale = bridge.tool_err(json!({"action": "screenshot", "window": token_a}));
    assert_eq!(stale["code"], "stale_token", "{stale}");

    let _ = std::fs::remove_file(&grim);
    let _ = std::fs::remove_file(&log);
}
