// SPDX-License-Identifier: GPL-3.0-or-later
//
// `viewport mcp` element tokens and background AT-SPI actions, headless.
//
// What only a real session can show: that a trusted pid from view.query
// correlates to the real AT-SPI application on the accessibility bus, that
// capture minted element tokens from that tree, that `click(element=N)` fires
// the button's accessible action on an occluded window and only reports
// verified/confirmed after the tree read-back changed, that `set_value` writes
// an editable entry and a Value slider and verifies each read-back, and that
// `type` inserts at the caret. It also runs the honest degraded path: with a
// session bus but no org.a11y.Bus, capture returns a structured code and empty
// elements instead of failing or hanging.
//
// Needs: dbus-daemon (for the private session bus), at-spi2-core's
// at-spi-bus-launcher/at-spi2-registryd (found on PATH, in /nix/store, or via
// ATSPI_BUS_LAUNCHER), and GTK4 development files (`pkg-config gtk4`) to
// compile the fixture. Where the launcher or GTK4 is missing the test prints a
// loud `skipped:` line and returns, the same as the other suites here.
//
// Exact headless environment documented in docs/ipc.md § AT-SPI element
// tokens; the key settings are ATSPI_DBUS_IMPLEMENTATION=dbus-daemon,
// XDG_DATA_DIRS containing at-spi2-core's share, GTK_A11Y=atspi and
// GDK_BACKEND=wayland.

mod common;

use common::{Client as IpcClient, Compositor};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Bridge client (spawns `viewport mcp` and speaks JSON-RPC on its pipes)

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
    fn start(socket: &Path, env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_viewport"));
        command
            .arg("mcp")
            .env_remove("VIEWPORT_SOCKET")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env("VIEWPORT_SOCKET", socket)
            .env("VIEWPORT_MCP_TIMEOUT_MS", "20000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in env {
            command.env(key, value);
        }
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
        let line = read_line_timeout(&mut self.stdout, Duration::from_secs(30));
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

// ---------------------------------------------------------------------------
// Processes the headless session needs, each killed (and logged) on drop.

struct ProcessGuard {
    child: Child,
    log: PathBuf,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl ProcessGuard {
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

fn spawn_logged(mut command: Command, log: PathBuf) -> Option<ProcessGuard> {
    let file = std::fs::File::create(&log).ok()?;
    let stderr = file.try_clone().ok()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(stderr));
    let child = command.spawn().ok()?;
    Some(ProcessGuard { child, log })
}

/// A private session bus with no host services, killed on drop.
struct SessionBus {
    child: Child,
    address: String,
}

impl Drop for SessionBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl SessionBus {
    fn start() -> Option<Self> {
        let config = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/private-session.conf"
        );
        let mut child = Command::new("dbus-daemon")
            .args(["--config-file", config, "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take().expect("piped");
        let mut address = String::new();
        if BufReader::new(stdout).read_line(&mut address).is_err() || address.trim().is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        Some(Self {
            child,
            address: address.trim().to_owned(),
        })
    }
}

fn private_runtime_dir(tag: &str) -> PathBuf {
    // Short path under /tmp: the accessibility bus lives in a unix socket
    // inside it, and sockaddr_un is 108 bytes.
    let short = PathBuf::from(format!("/tmp/vpa{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&short);
    std::fs::create_dir_all(&short).expect("runtime dir");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&short, std::fs::Permissions::from_mode(0o700))
        .expect("runtime dir mode");
    short
}

/// Find at-spi-bus-launcher and its share directory: env override, PATH, or a
/// nix store path (nixos-server has no at-spi2-core in the rust dev shell).
fn find_atspi() -> Option<(PathBuf, PathBuf)> {
    let share_of = |launcher: &Path| -> Option<PathBuf> {
        let prefix = launcher.parent()?.parent()?;
        let share = prefix.join("share");
        share.is_dir().then_some(share)
    };
    if let Ok(value) = std::env::var("ATSPI_BUS_LAUNCHER") {
        let path = PathBuf::from(value);
        if path.is_file() {
            if let Some(share) = share_of(&path) {
                return Some((path, share));
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(':') {
            let candidate = Path::new(dir).join("at-spi-bus-launcher");
            if candidate.is_file() {
                if let Some(share) = share_of(&candidate) {
                    return Some((candidate, share));
                }
            }
        }
    }
    let entries = std::fs::read_dir("/nix/store").ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains("-at-spi2-core-2."))
        })
        .collect();
    candidates.sort();
    for dir in candidates.into_iter().rev() {
        let launcher = dir.join("libexec/at-spi-bus-launcher");
        let share = dir.join("share");
        if launcher.is_file() && share.is_dir() {
            return Some((launcher, share));
        }
    }
    None
}

fn compile_gtk_fixture(dir: &Path) -> Option<PathBuf> {
    let cflags = Command::new("pkg-config")
        .args(["--cflags", "gtk4"])
        .output()
        .ok()?;
    if !cflags.status.success() {
        return None;
    }
    let libs = Command::new("pkg-config")
        .args(["--libs", "gtk4"])
        .output()
        .ok()?;
    if !libs.status.success() {
        return None;
    }
    let source = dir.join("gtk-footer.c");
    std::fs::write(&source, GTK_FIXTURE_C).expect("write fixture source");
    let binary = dir.join("gtk-fixture");
    let mut command = Command::new("cc");
    command.args(["-std=c11", "-Wall", "-Wextra"]);
    for flag in String::from_utf8_lossy(&cflags.stdout).split_whitespace() {
        command.arg(flag);
    }
    command.arg("-o").arg(&binary).arg(&source);
    for flag in String::from_utf8_lossy(&libs.stdout).split_whitespace() {
        command.arg(flag);
    }
    let status = command.status().ok()?;
    if !status.success() {
        panic!("could not compile the GTK4 fixture with `pkg-config gtk4` flags");
    }
    Some(binary)
}

fn a11y_bus_answering(bus: &SessionBus) -> bool {
    zbus::block_on(async {
        let Ok(conn) = zbus::connection::Builder::address(bus.address.as_str())
            .build()
            .await
        else {
            return false;
        };
        conn.call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await
        .is_ok()
    })
}

// ---------------------------------------------------------------------------
// Headless Viewport + GTK fixture plumbing

struct FixtureEnv<'a> {
    fixture: &'a Path,
    runtime: &'a Path,
    display: &'a str,
    bus_address: &'a str,
    share: &'a Path,
}

fn start_fixture(
    env: &FixtureEnv<'_>,
    title: &str,
    app_id: &str,
    occluder: bool,
    log: PathBuf,
) -> ProcessGuard {
    let mut command = Command::new(env.fixture);
    command
        .env("XDG_RUNTIME_DIR", env.runtime)
        .env("WAYLAND_DISPLAY", env.display)
        .env("GDK_BACKEND", "wayland")
        .env("GTK_A11Y", "atspi")
        .env("DBUS_SESSION_BUS_ADDRESS", env.bus_address)
        .env(
            "XDG_DATA_DIRS",
            format!(
                "{}:{}",
                env.share.display(),
                std::env::var("XDG_DATA_DIRS")
                    .unwrap_or_else(|_| "/run/current-system/sw/share".into())
            ),
        )
        .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
        .env("CUA_TEST_TITLE", title)
        .env("CUA_TEST_APP_ID", app_id);
    if occluder {
        command.env("CUA_TEST_OCCLUDER", "1");
    }
    spawn_logged(command, log).expect("spawn GTK fixture")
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

fn wait_for_rect(ipc: &mut IpcClient, id: u64, x: i64, y: i64, width: i64, height: i64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        ipc.send(r#"{"type":"view.query"}"#);
        for message in ipc.until("viewport.snapshot.complete") {
            if message["type"] == "view.added"
                && message["id"].as_u64() == Some(id)
                && message["rect"]["x"].as_i64() == Some(x)
                && message["rect"]["y"].as_i64() == Some(y)
                && message["rect"]["width"].as_i64() == Some(width)
                && message["rect"]["height"].as_i64() == Some(height)
            {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("window {id} never reached rect ({x},{y} {width}x{height})");
}

fn focused_view(ipc: &mut IpcClient) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        ipc.send(r#"{"type":"view.query"}"#);
        for message in ipc.until("viewport.snapshot.complete") {
            if message["type"] == "viewport.snapshot.complete" {
                return message["focused"].as_u64().unwrap_or(0);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("never got a view.query snapshot");
}

fn wait_for_focus(ipc: &mut IpcClient, id: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if focused_view(ipc) == id {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("window {id} never became focused");
}

fn wait_for_log_marker(guard: &ProcessGuard, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if guard.log().contains(needle) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("GTK log never contained {needle:?}; log:\n{}", guard.log());
}

fn tool_schema_has_element(bridge: &mut BridgeClient) {
    let tools = bridge.request("tools/list", json!({}));
    let properties = &tools["tools"][0]["inputSchema"]["properties"];
    assert!(
        properties.get("element").is_some(),
        "tool schema must expose `element`: {tools}"
    );
}

// ---------------------------------------------------------------------------
// Tests

#[test]
fn atspi_element_tokens_click_and_set_value_on_an_occluded_gtk_window() {
    let Some((launcher, share)) = find_atspi() else {
        eprintln!(
            "skipped: no at-spi-bus-launcher (put at-spi2-core on PATH, set ATSPI_BUS_LAUNCHER, or build nixpkgs#at-spi2-core)"
        );
        return;
    };
    let Some(bus) = SessionBus::start() else {
        eprintln!("skipped: no dbus-daemon to start a private session bus with");
        return;
    };
    let runtime = private_runtime_dir("ax");
    let scratch = std::env::temp_dir().join(format!("vpatspi-files-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).expect("scratch dir");
    let Some(fixture) = compile_gtk_fixture(&scratch) else {
        eprintln!("skipped: pkg-config gtk4 not available to compile the GTK4 fixture");
        let _ = std::fs::remove_dir_all(&runtime);
        return;
    };

    // ── private session bus + AT-SPI bus launcher ───────────────────────────
    let launcher_log = scratch.join("atspi-launcher.log");
    let mut launcher_command = Command::new(&launcher);
    launcher_command
        .arg("--launch-immediately")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
        .env(
            "XDG_DATA_DIRS",
            format!(
                "{}:{}",
                share.display(),
                std::env::var("XDG_DATA_DIRS")
                    .unwrap_or_else(|_| "/run/current-system/sw/share".into())
            ),
        );
    let _launcher =
        spawn_logged(launcher_command, launcher_log).expect("spawn at-spi-bus-launcher");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !a11y_bus_answering(&bus) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        a11y_bus_answering(&bus),
        "org.a11y.Bus never answered GetAddress"
    );

    // ── headless Viewport on its own runtime dir ────────────────────────────
    let compositor = Compositor::builder("mcp-atspi")
        .prefix("viewport-atspi")
        .no_shell()
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .start();
    let display = compositor
        .wayland_display()
        .expect("headless compositor never announced WAYLAND_DISPLAY");
    let mut ipc = compositor.connect();

    let fixture_env = FixtureEnv {
        fixture: &fixture,
        runtime: &runtime,
        display: &display,
        bus_address: &bus.address,
        share: &share,
    };
    let target = start_fixture(
        &fixture_env,
        "Viewport AT-SPI Test",
        "org.viewport.CuaTest",
        false,
        scratch.join("target.log"),
    );
    let target_id = view_id_for(&mut ipc, "org.viewport.CuaTest");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{target_id},"x":40,"y":40,"width":480,"height":460}}"#
    ));
    wait_for_rect(&mut ipc, target_id, 40, 40, 480, 460);

    // Full-screen red occluder over the target; raising it through focus_view
    // (the compositor's own focus path) puts it above the target in the stack,
    // so the target window is visually covered and not focused.
    let occluder = start_fixture(
        &fixture_env,
        "Occluder Window",
        "org.viewport.CuaOccluder",
        true,
        scratch.join("occluder.log"),
    );
    let occluder_id = view_id_for(&mut ipc, "org.viewport.CuaOccluder");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{occluder_id},"x":0,"y":0,"width":1280,"height":720}}"#
    ));
    wait_for_rect(&mut ipc, occluder_id, 0, 0, 1280, 720);

    let mut bridge = BridgeClient::start(
        &compositor.socket,
        &[
            ("DBUS_SESSION_BUS_ADDRESS", bus.address.as_str()),
            ("XDG_RUNTIME_DIR", runtime.to_str().expect("utf8 runtime")),
        ],
    );
    bridge.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    bridge.notify("notifications/initialized");
    tool_schema_has_element(&mut bridge);

    ipc.send(&format!(r#"{{"type":"view.focus","id":{occluder_id}}}"#));
    wait_for_focus(&mut ipc, occluder_id);

    // ── capture: the target window's real AT-SPI tree, with tokens ──────────
    let deadline = Instant::now() + Duration::from_secs(15);
    let capture = loop {
        let capture = bridge.tool(json!({"action": "capture"}));
        let served = capture["windows"]
            .as_array()
            .and_then(|windows| {
                windows
                    .iter()
                    .find(|window| window["app_id"] == "org.viewport.CuaTest")
            })
            .and_then(|window| window["elements"].as_array())
            .is_some_and(|elements| !elements.is_empty());
        if served || Instant::now() >= deadline {
            break capture;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(capture["ok"], true, "{capture}");
    assert_eq!(capture["a11y"]["available"], true, "{capture}");
    assert_eq!(
        capture["focused"].as_u64(),
        Some(occluder_id),
        "the occluder must hold focus while the target is backgrounded: {capture}"
    );
    let windows = capture["windows"].as_array().expect("windows");
    let target_window = windows
        .iter()
        .find(|window| window["app_id"] == "org.viewport.CuaTest")
        .unwrap_or_else(|| panic!("target window missing from capture: {capture}"));
    let elements = target_window["elements"]
        .as_array()
        .unwrap_or_else(|| panic!("target window has no elements: {target_window}"));
    assert!(
        elements.len() >= 5,
        "expected a real GTK accessibility tree, got {} elements",
        elements.len()
    );
    let element = |role: &str, name: &str| -> Value {
        elements
            .iter()
            .find(|item| item["role"] == role && item["name"] == name)
            .unwrap_or_else(|| panic!("no {role} named {name:?} in elements: {elements:#?}"))
            .clone()
    };
    let button = element("button", "Activate Target");
    let entry = element("text box", "Value Field");
    let slider = element("slider", "Drag Target");
    assert_eq!(button["actions"], json!(["Click"]), "{button}");
    assert_eq!(entry["editable"], true, "{entry}");
    assert_eq!(entry["text"], "seed", "{entry}");
    assert_eq!(slider["value"], json!(10.0), "{slider}");
    assert_eq!(
        entry["token"].as_str(),
        Some(
            format!(
                "{}:{}:e{}",
                capture["snapshot_id"].as_str().unwrap(),
                target_id,
                entry["index"]
            )
            .as_str()
        ),
        "element token shape: {entry}"
    );
    let window_token = target_window["token"]
        .as_str()
        .expect("window token")
        .to_owned();
    let button_index = button["index"].as_u64().expect("button index");
    let entry_token = entry["token"].as_str().expect("entry token").to_owned();
    let slider_token = slider["token"].as_str().expect("slider token").to_owned();
    eprintln!(
        "TRANSCRIPT capture: snapshot={} a11y={} target_window={} elements={} button={} entry={} slider={}",
        capture["snapshot_id"],
        capture["a11y"],
        target_id,
        elements.len(),
        button_index,
        entry["index"],
        slider["index"]
    );

    // ── click(element=N): background DoAction on the occluded button ────────
    let clicked = bridge.tool(json!({
        "action": "click",
        "token": window_token,
        "element": button_index
    }));
    assert_eq!(clicked["ok"], true, "{clicked}");
    assert_eq!(clicked["path"], "ax", "{clicked}");
    assert_eq!(clicked["delivery"]["mode"], "background", "{clicked}");
    assert_eq!(clicked["element_action"], "Click", "{clicked}");
    assert_eq!(clicked["verified"], true, "{clicked}");
    assert_eq!(clicked["effect"], "confirmed", "{clicked}");
    assert_eq!(
        clicked["readback"]["kind"], "ax_tree_signature",
        "{clicked}"
    );
    assert_eq!(clicked["readback"]["changed"], true, "{clicked}");
    wait_for_log_marker(&target, "BUTTON_CLICKED 1");
    assert_eq!(
        focused_view(&mut ipc),
        occluder_id,
        "a background AX click must not raise or focus the occluded window"
    );
    eprintln!("TRANSCRIPT click(element=N): {clicked}");

    // ── set_value on the editable entry, verified by Text read-back ──────────
    let set_entry = bridge.tool(json!({
        "action": "set_value",
        "element": entry_token,
        "value": "occluded-value"
    }));
    assert_eq!(set_entry["ok"], true, "{set_entry}");
    assert_eq!(set_entry["path"], "ax", "{set_entry}");
    assert_eq!(set_entry["verified"], true, "{set_entry}");
    assert_eq!(set_entry["effect"], "confirmed", "{set_entry}");
    assert_eq!(
        set_entry["readback"]["kind"], "text_readback",
        "{set_entry}"
    );
    assert_eq!(
        set_entry["readback"]["value"], "occluded-value",
        "{set_entry}"
    );
    wait_for_log_marker(&target, "ENTRY_CHANGED occluded-value");
    eprintln!("TRANSCRIPT set_value(entry): {set_entry}");

    // ── set_value on the slider, verified by Value.CurrentValue read-back ────
    let set_slider = bridge.tool(json!({
        "action": "set_value",
        "element": slider_token,
        "value": 42
    }));
    assert_eq!(set_slider["ok"], true, "{set_slider}");
    assert_eq!(set_slider["path"], "ax", "{set_slider}");
    assert_eq!(set_slider["verified"], true, "{set_slider}");
    assert_eq!(set_slider["effect"], "confirmed", "{set_slider}");
    assert_eq!(
        set_slider["readback"]["kind"], "value_readback",
        "{set_slider}"
    );
    assert_eq!(set_slider["readback"]["value"], json!(42.0), "{set_slider}");
    wait_for_log_marker(&target, "SLIDER_CHANGED 42.0");
    eprintln!("TRANSCRIPT set_value(slider): {set_slider}");

    // ── type into the editable: EditableText.InsertText at the caret ─────────
    let typed = bridge.tool(json!({
        "action": "type",
        "element": entry_token,
        "text": "AX"
    }));
    assert_eq!(typed["ok"], true, "{typed}");
    assert_eq!(typed["path"], "ax", "{typed}");
    assert_eq!(typed["verified"], true, "{typed}");
    assert_eq!(typed["effect"], "confirmed", "{typed}");
    let readback = typed["readback"]["value"]
        .as_str()
        .expect("type readback text");
    assert!(
        readback.contains("AX") && readback.contains("occluded-value"),
        "typed text readback: {readback:?}"
    );
    wait_for_log_marker(&target, "ENTRY_CHANGED AX");
    eprintln!("TRANSCRIPT type(element): {typed}");

    // Fresh capture shows the written state in the tree, and the old element
    // token is refused as stale_token against the new snapshot.
    let fresh = bridge.tool(json!({"action": "capture"}));
    let fresh_window = fresh["windows"]
        .as_array()
        .expect("fresh windows")
        .iter()
        .find(|window| window["app_id"] == "org.viewport.CuaTest")
        .expect("target in fresh capture");
    let fresh_elements = fresh_window["elements"].as_array().expect("fresh elements");
    let fresh_entry = fresh_elements
        .iter()
        .find(|item| item["role"] == "text box" && item["name"] == "Value Field")
        .expect("entry in fresh capture");
    assert!(
        fresh_entry["text"]
            .as_str()
            .unwrap_or_default()
            .contains("AX"),
        "fresh capture must show the inserted text: {fresh_entry}"
    );
    let fresh_slider = fresh_elements
        .iter()
        .find(|item| item["role"] == "slider" && item["name"] == "Drag Target")
        .expect("slider in fresh capture");
    assert_eq!(fresh_slider["value"], json!(42.0), "{fresh_slider}");
    let stale = bridge.tool_err(json!({"action": "click", "element": entry_token}));
    assert_eq!(stale["code"], "stale_token", "{stale}");
    eprintln!("TRANSCRIPT stale element token: {stale}");

    // ── bounding knobs: window filter, max_elements/max_text, elements:false ─
    let bounded = bridge.tool(json!({
        "action": "capture",
        "window": "org.viewport.CuaTest",
        "max_elements": 2
    }));
    assert_eq!(bounded["ok"], true, "{bounded}");
    let bounded_windows = bounded["windows"].as_array().expect("bounded windows");
    assert_eq!(
        bounded_windows.len(),
        1,
        "window filter bounds the capture: {bounded}"
    );
    assert_eq!(bounded_windows[0]["app_id"], "org.viewport.CuaTest");
    let bounded_elements = bounded_windows[0]["elements"]
        .as_array()
        .expect("bounded elements");
    assert_eq!(bounded_elements.len(), 2, "{bounded}");
    assert_eq!(bounded_windows[0]["elements_count"], 2, "{bounded}");
    assert_eq!(bounded_windows[0]["elements_truncated"], true, "{bounded}");

    let text_bounded = bridge.tool(json!({
        "action": "capture",
        "window": "org.viewport.CuaTest",
        "max_text": 2
    }));
    let text_windows = text_bounded["windows"].as_array().expect("text windows");
    assert_eq!(text_windows.len(), 1, "{text_bounded}");
    let text_elements = text_windows[0]["elements"]
        .as_array()
        .expect("text elements");
    let entry_text = text_elements
        .iter()
        .find(|item| item["role"] == "text box" && item["name"] == "Value Field")
        .expect("entry in text-bounded capture");
    let entry_text_value = entry_text["text"].as_str().expect("entry text");
    assert!(
        entry_text_value.chars().count() <= 2,
        "max_text bounds Text reads: {entry_text}"
    );
    assert_eq!(
        text_windows[0]["elements_truncated"], true,
        "{text_bounded}"
    );

    let no_elements = bridge.tool(json!({
        "action": "capture",
        "elements": false,
        "window": "org.viewport.CuaTest"
    }));
    let no_elements_windows = no_elements["windows"]
        .as_array()
        .expect("no-elements windows");
    assert_eq!(no_elements_windows.len(), 1, "{no_elements}");
    assert_eq!(no_elements_windows[0]["elements"], json!([]));
    assert_eq!(no_elements_windows[0]["elements_omitted"], true);
    assert_eq!(no_elements["a11y"]["enabled"], false);

    // ── delta: unchanged window omitted, cached elements reused ──────────────
    let delta_base = bridge.tool(json!({
        "action": "capture",
        "window": "org.viewport.CuaTest"
    }));
    let delta_base_id = delta_base["snapshot_id"]
        .as_str()
        .expect("delta base snapshot")
        .to_owned();
    let delta_entry_index = delta_base["windows"][0]["elements"]
        .as_array()
        .expect("delta base elements")
        .iter()
        .find(|item| item["role"] == "text box" && item["name"] == "Value Field")
        .expect("entry in delta base")["index"]
        .as_u64()
        .expect("entry index");
    let delta = bridge.tool(json!({
        "action": "capture",
        "since": delta_base_id,
        "window": "org.viewport.CuaTest"
    }));
    assert_eq!(delta["ok"], true, "{delta}");
    assert_eq!(delta["full"], false, "{delta}");
    assert_eq!(delta["delta"], true, "{delta}");
    assert_eq!(
        delta["windows"],
        json!([]),
        "an unchanged window is omitted from a delta capture: {delta}"
    );
    let delta_snapshot = delta["snapshot_id"].as_str().expect("delta snapshot");
    let cached_token = format!("{delta_snapshot}:{target_id}:e{delta_entry_index}");
    let reused = bridge.tool(json!({
        "action": "set_value",
        "element": cached_token,
        "value": "cached"
    }));
    assert_eq!(reused["ok"], true, "{reused}");
    assert_eq!(reused["path"], "ax", "{reused}");
    assert_eq!(reused["verified"], true, "{reused}");
    assert_eq!(reused["effect"], "confirmed", "{reused}");

    let _ = target;
    let _ = occluder;
    let _ = std::fs::remove_dir_all(&runtime);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn capture_degrades_without_an_a11y_bus_instead_of_hanging() {
    let Some(bus) = SessionBus::start() else {
        eprintln!("skipped: no dbus-daemon to start a private session bus with");
        return;
    };
    let runtime = private_runtime_dir("deg");
    let scratch = std::env::temp_dir().join(format!("vpatspi-deg-files-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).expect("scratch dir");
    let Some(fixture) = compile_gtk_fixture(&scratch) else {
        eprintln!("skipped: pkg-config gtk4 not available to compile the GTK4 fixture");
        let _ = std::fs::remove_dir_all(&runtime);
        return;
    };
    let share = PathBuf::from("/nonexistent-share");
    // A session bus exists here, but nothing owns org.a11y.Bus: no
    // at-spi-bus-launcher was started. That is the "a11y bus absent" degraded
    // path, and it must answer with a code rather than hang or fail capture.
    let compositor = Compositor::builder("mcp-atspi-degraded")
        .prefix("viewport-atspi-deg")
        .no_shell()
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .start();
    let display = compositor
        .wayland_display()
        .expect("headless compositor never announced WAYLAND_DISPLAY");
    let mut ipc = compositor.connect();
    let fixture_env = FixtureEnv {
        fixture: &fixture,
        runtime: &runtime,
        display: &display,
        bus_address: &bus.address,
        share: &share,
    };
    let _fixture = start_fixture(
        &fixture_env,
        "Viewport AT-SPI Degraded",
        "org.viewport.CuaDegraded",
        false,
        scratch.join("degraded.log"),
    );
    let target_id = view_id_for(&mut ipc, "org.viewport.CuaDegraded");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{target_id},"x":40,"y":40,"width":480,"height":460}}"#
    ));
    wait_for_rect(&mut ipc, target_id, 40, 40, 480, 460);

    let mut bridge = BridgeClient::start(
        &compositor.socket,
        &[
            ("DBUS_SESSION_BUS_ADDRESS", bus.address.as_str()),
            ("XDG_RUNTIME_DIR", runtime.to_str().expect("utf8 runtime")),
        ],
    );
    bridge.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    bridge.notify("notifications/initialized");

    let started = Instant::now();
    let capture = bridge.tool(json!({"action": "capture"}));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "degraded capture took {:?}; it must fail fast, not hang",
        started.elapsed()
    );
    assert_eq!(capture["ok"], true, "{capture}");
    assert_eq!(capture["a11y"]["available"], false, "{capture}");
    assert_eq!(capture["code"], "a11y_unavailable", "{capture}");
    let window = capture["windows"]
        .as_array()
        .expect("windows")
        .iter()
        .find(|window| window["app_id"] == "org.viewport.CuaDegraded")
        .unwrap_or_else(|| panic!("target window missing from degraded capture: {capture}"));
    assert_eq!(window["elements"], json!([]), "{window}");
    assert_eq!(window["elements_code"], "a11y_unavailable", "{window}");
    assert!(
        window["token"]
            .as_str()
            .is_some_and(|token| token.starts_with('s')),
        "window-rect token must still be minted on the degraded path: {window}"
    );
    let token = window["token"].as_str().expect("degraded window token");
    let degraded_element = format!(
        "{}:{}:e0",
        capture["snapshot_id"].as_str().expect("snapshot_id"),
        window["id"].as_u64().expect("window id")
    );
    for args in [
        json!({"action": "click", "element": 0, "token": token}),
        json!({"action": "type", "element": degraded_element.as_str(), "text": "x"}),
        json!({"action": "set_value", "element": 0, "token": token, "value": "x"}),
    ] {
        let error = bridge.tool_err(args);
        assert_eq!(
            error["code"], "a11y_unavailable",
            "degraded a11y code must survive element lookup: {error}"
        );
    }
    eprintln!("TRANSCRIPT degraded capture: {capture}");

    let _ = std::fs::remove_dir_all(&runtime);
    let _ = std::fs::remove_dir_all(&scratch);
}

// ---------------------------------------------------------------------------
// GTK4 fixture (MIT, same widget set as scripts/cua-driver-interop.sh): a
// button that prints BUTTON_CLICKED, an editable entry that prints
// ENTRY_CHANGED, a slider that prints SLIDER_CHANGED, and when
// CUA_TEST_OCCLUDER=1 is set a full-screen red occluder window.

const GTK_FIXTURE_C: &str = r##"/* SPDX-License-Identifier: MIT */
#include <gtk/gtk.h>
#include <stdio.h>

static int clicks = 0;
static GtkWidget *status_label;
static GtkWidget *g_button;
static GtkWidget *g_entry;
static GtkWidget *g_scroll;
static GtkWidget *g_scale;

static gboolean print_bounds(gpointer data)
{
	GtkWidget *window = GTK_WIDGET(data);
	int ww = gtk_widget_get_width(window);
	int wh = gtk_widget_get_height(window);
	g_print("WINDOW_BOUNDS %d %d\n", ww, wh);
	struct {
		const char *name;
		GtkWidget *widget;
	} widgets[] = {
		{ "button", g_button },
		{ "entry", g_entry },
		{ "scroll", g_scroll },
		{ "scale", g_scale },
	};
	for (size_t i = 0; i < G_N_ELEMENTS(widgets); i++) {
		graphene_rect_t rect;
		if (gtk_widget_compute_bounds(widgets[i].widget, window, &rect)) {
			g_print("BOUNDS %s %.0f %.0f %.0f %.0f\n", widgets[i].name,
				rect.origin.x, rect.origin.y, rect.size.width,
				rect.size.height);
		}
	}
	fflush(stdout);
	return G_SOURCE_REMOVE;
}

static void on_click(GtkButton *button, gpointer data)
{
	(void)button;
	(void)data;
	clicks++;
	char buf[64];
	snprintf(buf, sizeof buf, "clicked %d", clicks);
	gtk_label_set_text(GTK_LABEL(status_label), buf);
	g_print("BUTTON_CLICKED %d\n", clicks);
	fflush(stdout);
}

static void on_changed(GtkEditable *editable, gpointer data)
{
	(void)data;
	g_print("ENTRY_CHANGED %s\n", gtk_editable_get_text(editable));
	fflush(stdout);
}

static void on_scroll(GtkAdjustment *adj, gpointer data)
{
	(void)data;
	g_print("SCROLL_CHANGED %.1f\n", gtk_adjustment_get_value(adj));
	fflush(stdout);
}

static void on_entry_activate(GtkEntry *entry, gpointer data)
{
	(void)data;
	g_print("ENTRY_ACTIVATED %s\n", gtk_editable_get_text(GTK_EDITABLE(entry)));
	fflush(stdout);
}

static void draw_red(GtkDrawingArea *area, cairo_t *cr, int width, int height,
		     gpointer data)
{
	(void)area;
	(void)width;
	(void)height;
	(void)data;
	cairo_set_source_rgb(cr, 1.0, 0.0, 0.0);
	cairo_paint(cr);
}

static void on_scale(GtkRange *range, gpointer data)
{
	(void)data;
	g_print("SLIDER_CHANGED %.1f\n", gtk_range_get_value(range));
	fflush(stdout);
}

static void on_map(GtkWidget *widget, gpointer data)
{
	(void)data;
	g_timeout_add(500, print_bounds, widget);
}

static void on_activate(GtkApplication *app, gpointer data)
{
	(void)data;
	const char *title = g_getenv("CUA_TEST_TITLE");
	if (g_getenv("CUA_TEST_OCCLUDER") != NULL) {
		GtkWidget *occluder = gtk_application_window_new(app);
		gtk_window_set_title(GTK_WINDOW(occluder),
				     title ? title : "Occluder Window");
		gtk_window_set_default_size(GTK_WINDOW(occluder), 1280, 720);
		GtkWidget *area = gtk_drawing_area_new();
		gtk_widget_set_hexpand(area, TRUE);
		gtk_widget_set_vexpand(area, TRUE);
		gtk_drawing_area_set_draw_func(GTK_DRAWING_AREA(area), draw_red,
					       NULL, NULL);
		gtk_window_set_child(GTK_WINDOW(occluder), area);
		gtk_window_present(GTK_WINDOW(occluder));
		return;
	}
	GtkWidget *window = gtk_application_window_new(app);
	gtk_window_set_title(GTK_WINDOW(window), title ? title : "Viewport AT-SPI Test");
	gtk_window_set_default_size(GTK_WINDOW(window), 480, 460);

	GtkWidget *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 8);
	gtk_widget_set_margin_top(box, 16);
	gtk_widget_set_margin_bottom(box, 16);
	gtk_widget_set_margin_start(box, 16);
	gtk_widget_set_margin_end(box, 16);

	GtkWidget *heading = gtk_label_new("Viewport AT-SPI fixture");
	gtk_widget_set_halign(heading, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), heading);

	GtkWidget *button = gtk_button_new_with_label("Activate Target");
	gtk_widget_set_halign(button, GTK_ALIGN_START);
	g_signal_connect(button, "clicked", G_CALLBACK(on_click), NULL);
	gtk_box_append(GTK_BOX(box), button);
	g_button = button;

	GtkWidget *entry_label = gtk_label_new("Value Field");
	gtk_widget_set_halign(entry_label, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), entry_label);

	GtkWidget *entry = gtk_entry_new();
	gtk_editable_set_text(GTK_EDITABLE(entry), "seed");
	gtk_accessible_update_property(GTK_ACCESSIBLE(entry),
				       GTK_ACCESSIBLE_PROPERTY_LABEL, "Value Field", -1);
	g_signal_connect(entry, "changed", G_CALLBACK(on_changed), NULL);
	g_signal_connect(entry, "activate", G_CALLBACK(on_entry_activate), NULL);
	gtk_box_append(GTK_BOX(box), entry);
	g_entry = entry;

	GtkWidget *scroll = gtk_scrolled_window_new();
	gtk_accessible_update_property(GTK_ACCESSIBLE(scroll),
				       GTK_ACCESSIBLE_PROPERTY_LABEL, "Scroll Area", -1);
	gtk_widget_set_size_request(scroll, 320, 110);
	gtk_scrolled_window_set_policy(GTK_SCROLLED_WINDOW(scroll),
				       GTK_POLICY_NEVER, GTK_POLICY_AUTOMATIC);
	GtkWidget *grid = gtk_grid_new();
	gtk_grid_set_row_spacing(GTK_GRID(grid), 4);
	for (int i = 0; i < 40; i++) {
		char row[64];
		snprintf(row, sizeof row, "Row %02d - scrollable content", i);
		GtkWidget *label = gtk_label_new(row);
		gtk_widget_set_halign(label, GTK_ALIGN_START);
		gtk_grid_attach(GTK_GRID(grid), label, 0, i, 1, 1);
	}
	gtk_scrolled_window_set_child(GTK_SCROLLED_WINDOW(scroll), grid);
	g_scroll = scroll;
	GtkAdjustment *vadj =
		gtk_scrolled_window_get_vadjustment(GTK_SCROLLED_WINDOW(scroll));
	g_signal_connect(vadj, "value-changed", G_CALLBACK(on_scroll), NULL);
	gtk_box_append(GTK_BOX(box), scroll);

	GtkWidget *scale_label = gtk_label_new("Drag Target");
	gtk_widget_set_halign(scale_label, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), scale_label);

	GtkWidget *scale = gtk_scale_new_with_range(GTK_ORIENTATION_HORIZONTAL,
						    0.0, 100.0, 1.0);
	gtk_accessible_update_property(GTK_ACCESSIBLE(scale),
				       GTK_ACCESSIBLE_PROPERTY_LABEL, "Drag Target", -1);
	gtk_scale_set_draw_value(GTK_SCALE(scale), TRUE);
	gtk_range_set_value(GTK_RANGE(scale), 10.0);
	gtk_widget_set_size_request(scale, 400, 48);
	gtk_widget_set_halign(scale, GTK_ALIGN_START);
	g_signal_connect(scale, "value-changed", G_CALLBACK(on_scale), NULL);
	gtk_box_append(GTK_BOX(box), scale);
	g_scale = scale;

	status_label = gtk_label_new("idle");
	gtk_widget_set_halign(status_label, GTK_ALIGN_START);
	gtk_box_append(GTK_BOX(box), status_label);

	gtk_window_set_child(GTK_WINDOW(window), box);
	g_signal_connect(window, "map", G_CALLBACK(on_map), NULL);
	gtk_window_present(GTK_WINDOW(window));
}

int main(int argc, char **argv)
{
	const char *app_id = g_getenv("CUA_TEST_APP_ID");
	GtkApplication *app =
		gtk_application_new(app_id ? app_id : "org.viewport.CuaTest",
				    G_APPLICATION_DEFAULT_FLAGS);
	g_signal_connect(app, "activate", G_CALLBACK(on_activate), NULL);
	int status = g_application_run(G_APPLICATION(app), argc, argv);
	g_object_unref(app);
	return status;
}
"##;
