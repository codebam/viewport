// SPDX-License-Identifier: GPL-3.0-or-later
//
// The three network/bluetooth/power IPC verbs over a real private bus.
//
// `tests/services-ipc.test.sh` deliberately never sends `network.radio`,
// `network.disconnect` or `bluetooth.power` against the machine it runs on:
// each one would switch off or leave the operator's own radio. The compositor
// connects to the *system* bus for NetworkManager, BlueZ and UPower, though,
// and zbus's `Builder::system()` honours `DBUS_SYSTEM_BUS_ADDRESS`. Giving
// each test its own `dbus-daemon` and pointing the compositor at it is what
// makes the verbs safe to drive end to end: the only daemon that sees them is
// the stand-in in this file, which records what was written instead of
// touching a real radio.
//
// The unit tests inside `network.rs`, `bluetooth.rs` and `power.rs` cover the
// worker decisions. What only a compositor on a bus can show is the seam:
// `viewport msg`/the control socket reaches the worker, the worker writes the
// right property/method to the right name and object path, and the snapshot
// that follows reaches a subscriber as the documented event.
//
// Skipped, loudly, where there is no `dbus-daemon` to start — the same shape
// and reason as `remote_desktop.rs`.

mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use common::Compositor;

/// A message bus of this test's own, killed on drop.
struct Bus {
    child: Child,
    address: String,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Bus {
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
            return None;
        }
        Some(Bus {
            child,
            address: address.trim().to_owned(),
        })
    }
}

/// A compositor whose system bus is that private bus.
///
/// The session bus is pointed at the same daemon as well: the compositor also
/// claims notification/tray names at startup, and a test that let those onto
/// whatever bus the developer happens to be sitting in would be fighting the
/// live desktop.
fn compositor_on(
    bus: &Bus,
    tag: &str,
    config: Option<&std::path::Path>,
    owning: Option<std::path::PathBuf>,
) -> Compositor {
    let mut builder = Compositor::builder(tag)
        .prefix("viewport-dbus")
        .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.address)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address);
    if let Some(dir) = owning {
        builder = builder.owning(dir);
    }
    if let Some(config) = config {
        builder = builder.arg("--config").arg(config);
    }
    builder.start()
}

/// A scratch directory holding a config file, removed with the compositor.
fn config_dir(tag: &str, contents: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("viewport-dbus-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a config directory");
    let path = dir.join("config.json");
    std::fs::write(&path, contents).expect("writing the config");
    (dir, path)
}

// ---------------------------------------------------------------------------
// NetworkManager stand-in
// ---------------------------------------------------------------------------

const NM: &str = "org.freedesktop.NetworkManager";
const NM_MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_DEVICE_PATH: &str = "/org/freedesktop/NetworkManager/Devices/1";

struct NmState {
    /// `WirelessEnabled`, the property `network.radio` writes.
    wireless_enabled: AtomicBool,
    /// `State`, read into the snapshot's `state` word.
    state: u32,
    /// `Devices`, empty on a radio-only machine and one wireless device when
    /// `network.disconnect` needs an object to call `Disconnect` on.
    devices: Vec<zbus::OwnedObjectPath>,
    /// How many times the fake device's `Disconnect` method was called.
    disconnect_calls: AtomicUsize,
}

impl NmState {
    fn new(wireless_enabled: bool, state: u32, devices: Vec<zbus::OwnedObjectPath>) -> Self {
        Self {
            wireless_enabled: AtomicBool::new(wireless_enabled),
            state,
            devices,
            disconnect_calls: AtomicUsize::new(0),
        }
    }
}

struct MockManager(Arc<NmState>);

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl MockManager {
    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        self.0.wireless_enabled.load(Ordering::SeqCst)
    }

    #[zbus(property)]
    fn set_wireless_enabled(&self, enabled: bool) -> zbus::fdo::Result<()> {
        self.0.wireless_enabled.store(enabled, Ordering::SeqCst);
        Ok(())
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        self.0.state
    }

    #[zbus(property)]
    fn devices(&self) -> Vec<zbus::OwnedObjectPath> {
        self.0.devices.clone()
    }
}

struct MockNmDevice(Arc<NmState>);

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl MockNmDevice {
    fn disconnect(&self) {
        self.0.disconnect_calls.fetch_add(1, Ordering::SeqCst);
    }

    #[zbus(property)]
    fn device_type(&self) -> u32 {
        // NM_DEVICE_TYPE_WIFI
        2
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        // NM_DEVICE_STATE_ACTIVATED
        100
    }
}

/// Put the stand-in manager (and optionally one wireless device) on the bus.
fn serve_nm(bus: &Bus, state: Arc<NmState>, with_device: bool) -> zbus::Connection {
    let mut builder = zbus::connection::Builder::address(bus.address.as_str())
        .name(NM)
        .serve_at(NM_MANAGER_PATH, MockManager(state.clone()));
    if with_device {
        builder = builder.serve_at(NM_DEVICE_PATH, MockNmDevice(state));
    }
    zbus::block_on(builder.build()).expect("serving NetworkManager")
}

fn nm_device_path() -> zbus::OwnedObjectPath {
    zbus::OwnedObjectPath::try_from(NM_DEVICE_PATH).expect("a path")
}

// ---------------------------------------------------------------------------
// BlueZ stand-in
// ---------------------------------------------------------------------------

const BLUEZ: &str = "org.bluez";
const BLUEZ_ADAPTER_PATH: &str = "/org/bluez/hci0";

struct BluezState {
    powered: AtomicBool,
    discovering: AtomicBool,
    starts: AtomicUsize,
}

impl BluezState {
    fn new() -> Self {
        Self {
            powered: AtomicBool::new(false),
            discovering: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
        }
    }
}

type Interfaces = HashMap<String, HashMap<String, zbus::OwnedVariant>>;
type Objects = HashMap<zbus::OwnedObjectPath, Interfaces>;

struct FakeTree(Arc<BluezState>);

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl FakeTree {
    fn get_managed_objects(&self) -> Objects {
        let properties = HashMap::from([
            (
                "Powered".to_owned(),
                zbus::OwnedVariant::from(self.0.powered.load(Ordering::SeqCst)),
            ),
            (
                "Discovering".to_owned(),
                zbus::OwnedVariant::from(self.0.discovering.load(Ordering::SeqCst)),
            ),
            (
                "Alias".to_owned(),
                zbus::OwnedVariant::try_from(zbus::Variant::from("mock-adapter".to_owned()))
                    .expect("a string variant"),
            ),
        ]);
        let adapter_path =
            zbus::OwnedObjectPath::try_from(BLUEZ_ADAPTER_PATH).expect("an adapter path");
        HashMap::from([(
            adapter_path,
            HashMap::from([("org.bluez.Adapter1".to_owned(), properties)]),
        )])
    }
}

struct FakeAdapter(Arc<BluezState>);

#[zbus::interface(name = "org.bluez.Adapter1")]
impl FakeAdapter {
    fn start_discovery(&self) {
        self.0.starts.fetch_add(1, Ordering::SeqCst);
        self.0.discovering.store(true, Ordering::SeqCst);
    }

    fn stop_discovery(&self) {
        self.0.discovering.store(false, Ordering::SeqCst);
    }

    #[zbus(property)]
    fn discovering(&self) -> bool {
        self.0.discovering.load(Ordering::SeqCst)
    }

    #[zbus(property)]
    fn powered(&self) -> bool {
        self.0.powered.load(Ordering::SeqCst)
    }

    #[zbus(property)]
    fn set_powered(&self, powered: bool) -> zbus::fdo::Result<()> {
        self.0.powered.store(powered, Ordering::SeqCst);
        Ok(())
    }
}

fn serve_bluetooth(bus: &Bus, state: Arc<BluezState>) -> zbus::Connection {
    let builder = zbus::connection::Builder::address(bus.address.as_str())
        .name(BLUEZ)
        .serve_at("/", FakeTree(state.clone()))
        .serve_at(BLUEZ_ADAPTER_PATH, FakeAdapter(state));
    zbus::block_on(builder.build()).expect("serving BlueZ")
}

// ---------------------------------------------------------------------------
// UPower stand-in
// ---------------------------------------------------------------------------

const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const UPOWER_DEVICE_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";

struct UPowerState {
    on_battery: bool,
    lid_closed: bool,
    present: bool,
    percentage: f64,
    /// UPower device state: 2 is discharging.
    state: u32,
    time_to_empty: i64,
    time_to_full: i64,
    reads: AtomicUsize,
}

struct MockUPower(Arc<UPowerState>);

#[zbus::interface(name = "org.freedesktop.UPower")]
impl MockUPower {
    #[zbus(property)]
    fn on_battery(&self) -> bool {
        self.0.reads.fetch_add(1, Ordering::SeqCst);
        self.0.on_battery
    }

    #[zbus(property)]
    fn lid_is_closed(&self) -> bool {
        self.0.lid_closed
    }
}

struct MockUPowerDevice(Arc<UPowerState>);

#[zbus::interface(name = "org.freedesktop.UPower.Device")]
impl MockUPowerDevice {
    #[zbus(property)]
    fn is_present(&self) -> bool {
        self.0.present
    }

    #[zbus(property)]
    fn percentage(&self) -> f64 {
        self.0.reads.fetch_add(1, Ordering::SeqCst);
        self.0.percentage
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        self.0.state
    }

    #[zbus(property)]
    fn time_to_empty(&self) -> i64 {
        self.0.time_to_empty
    }

    #[zbus(property)]
    fn time_to_full(&self) -> i64 {
        self.0.time_to_full
    }
}

fn serve_upower(bus: &Bus, state: Arc<UPowerState>) -> zbus::Connection {
    let builder = zbus::connection::Builder::address(bus.address.as_str())
        .name(UPOWER)
        .serve_at(UPOWER_PATH, MockUPower(state.clone()))
        .serve_at(UPOWER_DEVICE_PATH, MockUPowerDevice(state));
    zbus::block_on(builder.build()).expect("serving UPower")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `network.radio` writes `WirelessEnabled` and the snapshot reports it.
#[test]
fn network_radio_switches_the_mock_radio_and_reports_it() {
    let Some(bus) = Bus::start() else {
        eprintln!("skipped: no dbus-daemon to start a private bus with");
        return;
    };
    let state = Arc::new(NmState::new(false, 70, Vec::new()));
    let _daemon = serve_nm(&bus, state.clone(), false);
    let compositor = compositor_on(&bus, "net-radio", None, None);

    let mut client = compositor.connect();
    client.send(r#"{"type":"network.radio","enabled":true}"#);

    let update = client.wait_for("network.update");
    assert_eq!(update["type"], "network.update");
    assert_eq!(update["available"], true, "{update}");
    assert_eq!(update["enabled"], true, "{update}");
    assert_eq!(update["state"], "connected", "{update}");
    assert_eq!(update["wireless"], false, "{update}");
    assert!(
        state.wireless_enabled.load(Ordering::SeqCst),
        "the request never reached the mock manager's WirelessEnabled: {update}"
    );
}

/// `network.disconnect` calls `Disconnect` on the wireless device.
#[test]
fn network_disconnect_calls_the_mock_wireless_device() {
    let Some(bus) = Bus::start() else {
        eprintln!("skipped: no dbus-daemon to start a private bus with");
        return;
    };
    let state = Arc::new(NmState::new(true, 70, vec![nm_device_path()]));
    let _daemon = serve_nm(&bus, state.clone(), true);
    let compositor = compositor_on(&bus, "net-disconnect", None, None);

    let mut client = compositor.connect();
    client.send(r#"{"type":"network.disconnect"}"#);

    let update = client.wait_for("network.update");
    assert_eq!(update["type"], "network.update");
    assert_eq!(update["available"], true, "{update}");
    assert_eq!(update["enabled"], true, "{update}");
    assert_eq!(update["wireless"], true, "{update}");
    assert!(
        state.disconnect_calls.load(Ordering::SeqCst) >= 1,
        "the request never reached the mock device's Disconnect: {update}"
    );
}

/// `bluetooth.power` writes `Powered` and the open-picker snapshot reports it.
///
/// The picker is opened first (`bluetooth.scan enabled=true`) because the
/// worker deliberately publishes snapshots only while somebody is watching;
/// the power verb itself is the command under test, and the mock's atomic is
/// what says the write reached it rather than the event being inferred.
#[test]
fn bluetooth_power_switches_the_mock_adapter_and_reports_it() {
    let Some(bus) = Bus::start() else {
        eprintln!("skipped: no dbus-daemon to start a private bus with");
        return;
    };
    let state = Arc::new(BluezState::new());
    let _daemon = serve_bluetooth(&bus, state.clone());
    let compositor = compositor_on(&bus, "bt-power", None, None);

    let mut client = compositor.connect();

    // Opening the picker reads the tree and starts discovery: the snapshot
    // before discovery, then the one after it.
    client.send(r#"{"type":"bluetooth.scan","enabled":true}"#);
    let opened = client.wait_for("bluetooth.update");
    assert_eq!(opened["available"], true, "{opened}");
    assert_eq!(opened["powered"], false, "{opened}");
    assert_eq!(opened["discovering"], false, "{opened}");
    assert_eq!(opened["adapter"], "mock-adapter", "{opened}");
    let scanning = client.wait_for("bluetooth.update");
    assert_eq!(scanning["discovering"], true, "{scanning}");
    assert!(state.starts.load(Ordering::SeqCst) >= 1);

    client.send(r#"{"type":"bluetooth.power","enabled":true}"#);
    let powered = client.wait_for("bluetooth.update");
    assert_eq!(powered["available"], true, "{powered}");
    assert_eq!(powered["powered"], true, "{powered}");
    assert_eq!(powered["discovering"], true, "{powered}");
    assert_eq!(powered["adapter"], "mock-adapter", "{powered}");
    assert!(
        state.powered.load(Ordering::SeqCst),
        "the request never reached the mock adapter's Powered: {powered}"
    );
}

/// `power.update` carries what UPower's mock answers, after a forced refresh.
///
/// `config.lid ignore` keeps the worker off at startup (no battery widget is
/// drawn in a headless session), which means the subscriber is connected
/// before the first snapshot exists; moving the lid policy to `blank` starts
/// the worker and forces the read the event comes from.
#[test]
fn power_update_carries_the_mock_upower_snapshot() {
    let Some(bus) = Bus::start() else {
        eprintln!("skipped: no dbus-daemon to start a private bus with");
        return;
    };
    let state = Arc::new(UPowerState {
        on_battery: true,
        lid_closed: false,
        present: true,
        percentage: 73.0,
        state: 2,
        time_to_empty: 3600,
        time_to_full: 0,
        reads: AtomicUsize::new(0),
    });
    let _daemon = serve_upower(&bus, state.clone());

    let (dir, config) = config_dir("power", r#"{"lid":"ignore"}"#);
    let compositor = compositor_on(&bus, "power", Some(&config), Some(dir));

    let mut client = compositor.connect();
    client.send(r#"{"type":"config.lid","action":"blank"}"#);

    let update = client.wait_for("power.update");
    assert_eq!(update["type"], "power.update");
    assert_eq!(update["on_battery"], true, "{update}");
    assert_eq!(update["lid_closed"], false, "{update}");
    let batteries = update["batteries"].as_array().expect("batteries");
    assert_eq!(batteries.len(), 1, "{update}");
    assert_eq!(batteries[0]["percentage"], 73.0, "{update}");
    assert_eq!(batteries[0]["state"], "discharging", "{update}");
    assert_eq!(batteries[0]["time_to_empty"], 3600, "{update}");
    assert!(batteries[0].get("time_to_full").is_none(), "{update}");
    assert!(
        state.reads.load(Ordering::SeqCst) > 0,
        "the snapshot did not come from the mock UPower: {update}"
    );
}
