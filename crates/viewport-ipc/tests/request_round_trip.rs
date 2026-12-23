// SPDX-License-Identifier: MIT
//
// Table-driven pin of every `Request` variant's wire form.
//
// The table below constructs one representative of each of the 113 variants
// with non-default values wherever a field has one, so a field that stops
// serialising, starts serialising under another name, or deserialises back
// to its default instead of the sent value, breaks the round trip. The
// table is not trusted on its own word: `schema::request_variants()` reads
// the enum out of `request.rs` at compile time, and the tests demand the
// table and the schema name exactly the same variants, wire names and
// field sets — so a variant added, removed or renamed without touching
// this file fails here rather than silently going unpinned.
use std::collections::{BTreeMap, BTreeSet};

use viewport_ipc::event::{GestureKind, LayoutExtension, VrrMode};
use viewport_ipc::geometry::{Box, PartialBox, Transform};
use viewport_ipc::parse;
use viewport_ipc::request::{
    GestureCaptureSpec, ModeRequest, OutputConfigure, OverlayRect, Secret, ViewLayout, Workspace,
};
use viewport_ipc::schema::request_variants;
use viewport_ipc::Request;

/// One representative per `Request` variant, keyed by variant identifier,
/// with every field set to a value a default would not produce.
fn representatives() -> Vec<(&'static str, Request)> {
    vec![
        (
            "ViewLayout",
            Request::ViewLayout(ViewLayout {
                id: 7,
                box_: PartialBox {
                    x: Some(10),
                    y: Some(20),
                    width: Some(800),
                    height: Some(600),
                },
                scale: Some(0.5),
                clip: Some(PartialBox {
                    x: Some(1),
                    y: Some(2),
                    width: Some(3),
                    height: Some(40),
                }),
                frame: Some(Box::new(0, 0, 804, 604)),
                floating: true,
                square: true,
            }),
        ),
        (
            "ViewVisible",
            Request::ViewVisible {
                id: 7,
                visible: false,
            },
        ),
        (
            "ViewFullscreen",
            Request::ViewFullscreen {
                id: 7,
                fullscreen: true,
            },
        ),
        (
            "ViewMaximized",
            Request::ViewMaximized {
                id: 7,
                maximized: true,
            },
        ),
        (
            "ViewMinimized",
            Request::ViewMinimized {
                id: 7,
                minimized: true,
            },
        ),
        ("ViewFocus", Request::ViewFocus { id: 7 }),
        ("ViewClose", Request::ViewClose { id: 7 }),
        (
            "ViewOpacity",
            Request::ViewOpacity {
                id: 7,
                opacity: 0.5,
            },
        ),
        (
            "ViewOpacityRule",
            Request::ViewOpacityRule {
                id: 7,
                opacity: 0.75,
            },
        ),
        (
            "ViewCapture",
            Request::ViewCapture {
                id: 7,
                capture: true,
            },
        ),
        (
            "ViewTearing",
            Request::ViewTearing {
                id: 7,
                tearing: true,
            },
        ),
        ("ViewBlur", Request::ViewBlur { id: 7, blur: true }),
        (
            "ViewIdleInhibit",
            Request::ViewIdleInhibit {
                id: 7,
                inhibit: true,
            },
        ),
        (
            "ViewConfinePointer",
            Request::ViewConfinePointer {
                id: 7,
                confine: true,
            },
        ),
        (
            "ViewAnrResolve",
            Request::ViewAnrResolve {
                id: 7,
                action: "quit".into(),
            },
        ),
        (
            "ViewDecorations",
            Request::ViewDecorations {
                id: 7,
                decorate: Some(false),
            },
        ),
        ("ViewQuery", Request::ViewQuery { since: Some(7) }),
        ("BackgroundFocus", Request::BackgroundFocus),
        ("ShellFocus", Request::ShellFocus),
        (
            "ScreencastRect",
            Request::ScreencastRect {
                x: 1,
                y: 2,
                width: 300,
                height: 200,
            },
        ),
        ("ShellOverview", Request::ShellOverview { active: true }),
        (
            "SessionSave",
            Request::SessionSave {
                state: "saved-state".into(),
            },
        ),
        ("SessionQuery", Request::SessionQuery),
        ("SessionLockQuery", Request::SessionLockQuery),
        ("SessionLock", Request::SessionLock),
        (
            "SessionLockDrawn",
            Request::SessionLockDrawn { generation: 3 },
        ),
        (
            "SessionUnlock",
            Request::SessionUnlock {
                generation: 3,
                password: Secret("hunter2".into()),
            },
        ),
        (
            "NotificationAction",
            Request::NotificationAction {
                id: 9,
                action: Some("open".into()),
            },
        ),
        (
            "NotificationDismiss",
            Request::NotificationDismiss { id: 9 },
        ),
        ("NotificationExpire", Request::NotificationExpire { id: 9 }),
        ("NotificationList", Request::NotificationList),
        (
            "NotificationForget",
            Request::NotificationForget { id: Some(9) },
        ),
        (
            "TrayActivate",
            Request::TrayActivate {
                id: "tray-1".into(),
                button: "primary".into(),
                x: 11,
                y: 22,
            },
        ),
        ("ClipboardQuery", Request::ClipboardQuery),
        ("ClipboardPaste", Request::ClipboardPaste { id: 5 }),
        ("ClipboardForget", Request::ClipboardForget { id: Some(5) }),
        (
            "LauncherQuery",
            Request::LauncherQuery {
                filter: Some("term".into()),
            },
        ),
        (
            "LauncherLaunch",
            Request::LauncherLaunch {
                id: 4,
                generation: 2,
            },
        ),
        (
            "MprisControl",
            Request::MprisControl {
                action: "next".into(),
            },
        ),
        (
            "AiLogin",
            Request::AiLogin {
                provider: "openai".into(),
            },
        ),
        (
            "PowerProfile",
            Request::PowerProfile {
                profile: "balanced".into(),
            },
        ),
        (
            "PowerAction",
            Request::PowerAction {
                action: "suspend".into(),
            },
        ),
        (
            "OskKey",
            Request::OskKey {
                keysym: 0x61,
                pressed: true,
            },
        ),
        (
            "NetworkScan",
            Request::NetworkScan {
                enabled: Some(true),
            },
        ),
        (
            "NetworkConnect",
            Request::NetworkConnect {
                ssid: "Home".into(),
                passphrase: Some("hunter2".into()),
            },
        ),
        ("NetworkDisconnect", Request::NetworkDisconnect),
        (
            "NetworkRadio",
            Request::NetworkRadio {
                enabled: Some(false),
            },
        ),
        (
            "BluetoothPower",
            Request::BluetoothPower {
                enabled: Some(true),
            },
        ),
        (
            "BluetoothScan",
            Request::BluetoothScan {
                enabled: Some(true),
            },
        ),
        (
            "BluetoothDevice",
            Request::BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".into(),
                action: "pair".into(),
            },
        ),
        (
            "TrayMenuClick",
            Request::TrayMenuClick {
                id: "tray-1".into(),
                item: 2,
            },
        ),
        (
            "TrayMenuClosed",
            Request::TrayMenuClosed {
                id: "tray-1".into(),
            },
        ),
        (
            "TrayMenuKey",
            Request::TrayMenuKey {
                id: "tray-1".into(),
                key: "down".into(),
                item: Some(2),
            },
        ),
        (
            "TrayScroll",
            Request::TrayScroll {
                id: "tray-1".into(),
                delta: -1,
                orientation: "vertical".into(),
            },
        ),
        (
            "ShellOverlay",
            Request::ShellOverlay {
                rects: vec![OverlayRect {
                    x: 0,
                    y: 10,
                    width: 300,
                    height: 120,
                    passthrough: true,
                    keep_focus: true,
                    blur: true,
                }],
            },
        ),
        (
            "WorkspaceList",
            Request::WorkspaceList {
                workspaces: vec![Workspace {
                    id: "1".into(),
                    name: "1".into(),
                    output: Some("DP-1".into()),
                    active: true,
                    urgent: true,
                    hidden: true,
                }],
            },
        ),
        (
            "OutputConfigure",
            Request::OutputConfigure(OutputConfigure {
                name: "DP-1".into(),
                enabled: Some(true),
                mode: Some(ModeRequest {
                    width: 1920,
                    height: 1080,
                    refresh: 60_000,
                }),
                scale: Some(1.5),
                transform: Some(Transform::_90),
                adaptive_sync: Some(true),
                vrr: Some(VrrMode::Always),
                mirror: Some("HDMI-A-1".into()),
                x: Some(1920),
                y: Some(0),
            }),
        ),
        (
            "OutputHdr",
            Request::OutputHdr {
                name: Some("DP-1".into()),
                enabled: Some(true),
            },
        ),
        ("OutputConfirm", Request::OutputConfirm),
        ("OutputRevert", Request::OutputRevert),
        (
            "OutputActive",
            Request::OutputActive {
                name: "DP-1".into(),
            },
        ),
        (
            "GestureCapture",
            Request::GestureCapture {
                gestures: vec![GestureCaptureSpec {
                    kind: GestureKind::Swipe,
                    fingers: 3,
                }],
            },
        ),
        ("OutputQuery", Request::OutputQuery),
        ("OutputTestAdd", Request::OutputTestAdd),
        (
            "OutputTestRemove",
            Request::OutputTestRemove {
                name: Some("DP-1".into()),
            },
        ),
        (
            "BindAdd",
            Request::BindAdd {
                chord: "Mod4+t".into(),
                action: "terminal".into(),
            },
        ),
        (
            "ShellCommand",
            Request::ShellCommand {
                command: "workspace.switch".into(),
                args: vec!["2".into()],
            },
        ),
        (
            "ShellExec",
            Request::ShellExec {
                command: "wpctl get-volume @DEFAULT_AUDIO_SINK@".into(),
            },
        ),
        ("StatusRefresh", Request::StatusRefresh),
        (
            "StatusVolume",
            Request::StatusVolume {
                target: "sink".into(),
                delta: Some(-5),
                mute: true,
            },
        ),
        ("InputPointer", Request::InputPointer { x: 10.5, y: 20.5 }),
        (
            "InputButton",
            Request::InputButton {
                button: 272,
                pressed: false,
            },
        ),
        (
            "InputKey",
            Request::InputKey {
                keycode: 29,
                pressed: false,
            },
        ),
        ("InputScroll", Request::InputScroll { dx: 1, dy: -2 }),
        ("Quit", Request::Quit),
        (
            "ConfigGaps",
            Request::ConfigGaps {
                inner: Some(8),
                outer: Some(4),
                smart: Some(true),
            },
        ),
        (
            "ConfigBorder",
            Request::ConfigBorder {
                radius: Some(6),
                width: Some(2),
                smart: Some(true),
                animated: Some(false),
            },
        ),
        (
            "ConfigWallpaper",
            Request::ConfigWallpaper {
                path: Some("/tmp/w.png".into()),
                mode: Some("fill".into()),
            },
        ),
        (
            "ConfigWallpaperOptions",
            Request::ConfigWallpaperOptions {
                options: Some(serde_json::json!({"key": "value"})),
            },
        ),
        (
            "ConfigDarkMode",
            Request::ConfigDarkMode {
                enabled: Some(true),
            },
        ),
        (
            "ConfigGameMode",
            Request::ConfigGameMode {
                enabled: Some(true),
            },
        ),
        (
            "ConfigCursor",
            Request::ConfigCursor {
                hide_after_ms: Some(0),
                hide_on_key_press: Some(true),
                hide_on_touch: Some(true),
                theme: Some("breeze_cursors".into()),
                size: Some(24),
                follow_mouse: Some(true),
                follow_mouse_threshold: Some(1.5),
                follow_mouse_shrink: Some(2.0),
                no_warps: Some(true),
                warp_on_change_workspace: Some(1),
            },
        ),
        (
            "ConfigMotion",
            Request::ConfigMotion {
                enabled: Some(true),
                duration: Some(250.0),
                slow: Some(500.0),
                ease: Some("ease-out".into()),
            },
        ),
        (
            "ConfigGroup",
            Request::ConfigGroup {
                auto_group: Some(true),
            },
        ),
        (
            "ConfigClock",
            Request::ConfigClock {
                locale: Some("en-GB".into()),
                hour12: Some(false),
                format: Some("%H:%M".into()),
            },
        ),
        (
            "ConfigBar",
            Request::ConfigBar {
                mode: Some("docked".into()),
            },
        ),
        (
            "ConfigBarBlur",
            Request::ConfigBarBlur {
                enabled: Some(true),
            },
        ),
        (
            "ConfigBarWidgets",
            Request::ConfigBarWidgets {
                widgets: Some(serde_json::json!(["clock"])),
            },
        ),
        (
            "ConfigBarItems",
            Request::ConfigBarItems {
                items: Some(serde_json::json!(["clock"])),
            },
        ),
        (
            "ConfigLogo",
            Request::ConfigLogo {
                enabled: Some(false),
            },
        ),
        (
            "ConfigTutorial",
            Request::ConfigTutorial {
                enabled: Some(true),
            },
        ),
        (
            "ConfigTilingMode",
            Request::ConfigTilingMode {
                mode: Some("bsp".into()),
            },
        ),
        (
            "ConfigLayout",
            Request::ConfigLayout {
                layout: Some("scrolling".into()),
            },
        ),
        (
            "ConfigLayoutExtensions",
            Request::ConfigLayoutExtensions {
                extensions: Some(vec![LayoutExtension {
                    name: "mine".into(),
                    url: "file:///tmp/mine.js".into(),
                }]),
            },
        ),
        (
            "ConfigFocusCrossesOutputs",
            Request::ConfigFocusCrossesOutputs {
                enabled: Some(true),
            },
        ),
        (
            "ConfigOsk",
            Request::ConfigOsk {
                mode: Some("auto".into()),
            },
        ),
        (
            "ConfigTray",
            Request::ConfigTray {
                enabled: Some(true),
            },
        ),
        (
            "ConfigClipboardHistory",
            Request::ConfigClipboardHistory { limit: Some(50) },
        ),
        (
            "ConfigIconTheme",
            Request::ConfigIconTheme {
                theme: Some("Papirus".into()),
            },
        ),
        (
            "ConfigTheme",
            Request::ConfigTheme {
                value: Some(serde_json::json!({"accent": "#88c0d0"})),
            },
        ),
        (
            "ConfigRules",
            Request::ConfigRules {
                value: Some(serde_json::json!([{"class": "Firefox", "capture": false}])),
            },
        ),
        (
            "ConfigLayerRules",
            Request::ConfigLayerRules {
                rules: Some(serde_json::json!([])),
            },
        ),
        (
            "ConfigDecorations",
            Request::ConfigDecorations {
                mode: Some("client".into()),
            },
        ),
        (
            "ConfigWorkspaces",
            Request::ConfigWorkspaces {
                rules: Some(serde_json::json!({"1": {"gaps": 4}})),
            },
        ),
        (
            "ConfigOpacity",
            Request::ConfigOpacity {
                active: Some(1.0),
                inactive: Some(0.9),
                fullscreen: Some(1.0),
            },
        ),
        (
            "ConfigIdle",
            Request::ConfigIdle {
                lock_after: Some(300),
                blank_after: Some(600),
                lock_delay: Some(5),
                lock_command: Some(String::new()),
                dim_after: Some(120),
                dim_floor: Some(0.3),
            },
        ),
        (
            "ConfigLid",
            Request::ConfigLid {
                action: Some("lock".into()),
            },
        ),
        (
            "ConfigKeyboard",
            Request::ConfigKeyboard {
                layout: Some("us".into()),
                variant: Some(String::new()),
                options: Some("compose:ralt".into()),
                rules: Some("evdev".into()),
                model: Some("pc105".into()),
                repeat_rate: Some(30),
                repeat_delay: Some(400),
            },
        ),
        (
            "ConfigInput",
            Request::ConfigInput {
                device: Some("*".into()),
                tap: Some(true),
                tap_drag: Some(true),
                natural_scroll: Some(true),
                left_handed: Some(false),
                middle_emulation: Some(true),
                disable_while_typing: Some(true),
                accel_speed: Some(0.5),
                accel_profile: Some("adaptive".into()),
                click_method: Some("clickfinger".into()),
                scroll_method: Some("two_finger".into()),
                scroll_factor: Some(1.5),
                emulate_discrete_scroll: Some(true),
                scroll_button: Some(274),
                scroll_button_lock: Some(true),
                drag_3fg: Some(true),
            },
        ),
        (
            "ConfigNotifications",
            Request::ConfigNotifications {
                sound_file: Some("/tmp/n.wav".into()),
                sound_name: Some("message".into()),
                history: Some(20),
                dnd: Some(true),
            },
        ),
        (
            "ConfigMagnify",
            Request::ConfigMagnify {
                step: Some(0.25),
                max: Some(4.0),
            },
        ),
        ("ConfigSave", Request::ConfigSave),
        ("ExtensionsQuery", Request::ExtensionsQuery),
        (
            "ExtensionsReload",
            Request::ExtensionsReload {
                id: Some("ext-1".into()),
            },
        ),
        (
            "ConfigExtensions",
            Request::ConfigExtensions {
                enabled: Some(true),
                hot_reload: Some(false),
                enable: Some(vec!["a".into()]),
                disable: Some(vec!["b".into()]),
            },
        ),
    ]
}

/// The table and the enum must name the same variants — no variant may join
/// or leave `Request` without this file being updated in the same change,
/// and no wire name may be claimed by two variants.
#[test]
fn representatives_cover_every_request_variant_exactly_once() {
    let schema = request_variants();
    assert!(
        schema.len() >= 100,
        "the schema was not read properly: {} variants",
        schema.len()
    );

    let schema_idents: BTreeSet<&str> = schema.iter().map(|v| v.ident).collect();
    let schema_wires: BTreeSet<&str> = schema.iter().map(|v| v.wire_name).collect();
    assert_eq!(
        schema_idents.len(),
        schema.len(),
        "schema has duplicate variant identifiers"
    );
    assert_eq!(
        schema_wires.len(),
        schema.len(),
        "schema has duplicate wire names"
    );

    let reps = representatives();
    assert_eq!(
        reps.len(),
        schema.len(),
        "table has {} representatives for {} schema variants",
        reps.len(),
        schema.len()
    );
    let rep_idents: BTreeSet<&str> = reps.iter().map(|(ident, _)| *ident).collect();
    assert_eq!(
        rep_idents.len(),
        reps.len(),
        "table has duplicate representatives"
    );
    assert_eq!(
        rep_idents,
        schema_idents,
        "table and schema disagree on the Request variants: \
         missing from table: {:?}, not in schema: {:?}",
        schema_idents.difference(&rep_idents).collect::<Vec<_>>(),
        rep_idents.difference(&schema_idents).collect::<Vec<_>>(),
    );
}

/// Every representative serialises under its schema wire name, carries
/// exactly its schema field set, and parses back — through both
/// `serde_json` and the crate's staged `parse` — to the value it started
/// from. Because the representatives are built with non-default values,
/// a field dropped on the way out that deserialises to its default still
/// fails the field-set check, and a changed default fails the round trip.
#[test]
fn every_request_variant_round_trips_under_its_wire_name() {
    let schema: BTreeMap<&str, _> = request_variants()
        .into_iter()
        .map(|v| (v.ident, v))
        .collect();

    for (ident, request) in representatives() {
        let variant = &schema[ident];
        let wire = variant.wire_name;

        let json = serde_json::to_string(&request)
            .unwrap_or_else(|e| panic!("{ident} ({wire}) should serialise: {e}"));
        let value: serde_json::Value = serde_json::from_str(&json)
            .unwrap_or_else(|_| panic!("{ident} ({wire}) serialised to invalid JSON: {json}"));
        let object = value
            .as_object()
            .unwrap_or_else(|| panic!("{ident} ({wire}) serialised to a non-object: {json}"));

        assert_eq!(
            object.get("type").and_then(serde_json::Value::as_str),
            Some(wire),
            "{ident} serialised under the wrong wire name: {json}"
        );

        let keys: BTreeSet<&str> = object
            .keys()
            .map(String::as_str)
            .filter(|k| *k != "type")
            .collect();
        let fields: BTreeSet<&str> = variant.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            keys, fields,
            "{ident} ({wire}) serialised fields {keys:?} != schema fields {fields:?}: {json}"
        );

        let via_serde: Request = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("{ident} ({wire}) should parse back: {e}: {json}"));
        assert_eq!(
            via_serde, request,
            "{ident} ({wire}) did not round-trip: {json}"
        );

        let via_parse = parse(json.as_bytes())
            .unwrap_or_else(|e| panic!("{ident} ({wire}) should parse via parse(): {e}: {json}"));
        assert_eq!(
            via_parse, request,
            "{ident} ({wire}) parse() mismatch: {json}"
        );

        assert_eq!(
            serde_json::to_value(&via_parse).expect("re-serialise"),
            value,
            "{ident} ({wire}) re-serialisation drifted: {json}"
        );
    }
}

/// The schema-driven half: any variant whose every field is optional (or
/// absent entirely) must accept the bare `{"type": ...}` message the shell
/// sends for those, and that accepted form must round-trip too. Variants
/// with a required field refuse the bare message and are skipped — the
/// table above is what pins those.
#[test]
fn bare_messages_that_parse_round_trip() {
    let mut covered = 0;
    for variant in request_variants() {
        let bare = format!(r#"{{"type":"{}"}}"#, variant.wire_name);
        let Ok(parsed) = serde_json::from_str::<Request>(&bare) else {
            continue;
        };
        covered += 1;
        let json = serde_json::to_string(&parsed).expect("bare form should serialise");
        let reparsed: Request = serde_json::from_str(&json).unwrap_or_else(|e| {
            panic!(
                "{} bare form should re-parse: {e}: {json}",
                variant.wire_name
            )
        });
        assert_eq!(
            reparsed, parsed,
            "{} bare form did not round-trip: {json}",
            variant.wire_name
        );
        assert_eq!(
            parse(json.as_bytes()).expect("bare form should parse via parse()"),
            parsed,
            "{} bare form parse() mismatch: {json}",
            variant.wire_name
        );
    }
    assert!(
        covered >= 20,
        "suspiciously few bare forms parsed: {covered}"
    );
}

/// The two representatives carrying a secret must not leak it through
/// `Debug` — `Request`'s manual `Debug` exists for exactly this, and the
/// table's `hunter2` values make a regression visible.
#[test]
fn secret_bearing_variants_do_not_log_their_secrets() {
    for (ident, request) in representatives() {
        if !matches!(
            request,
            Request::SessionUnlock { .. } | Request::NetworkConnect { .. }
        ) {
            continue;
        }
        let shown = format!("{request:?}");
        assert!(
            !shown.contains("hunter2"),
            "{ident} leaked its secret in Debug: {shown}"
        );
        assert!(
            shown.contains("<secret>"),
            "{ident} Debug should show the redaction placeholder: {shown}"
        );
    }
}
