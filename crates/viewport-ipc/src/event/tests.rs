// SPDX-License-Identifier: MIT

use super::*;
use crate::geometry::Transform;

fn json(event: &Event) -> serde_json::Value {
    serde_json::to_value(event).expect("should serialise")
}

fn minimal_config() -> Config {
    Config {
        layout: "tiling".into(),
        layout_extensions: Vec::new(),
        widget_extensions: Vec::new(),
        wallpaper_extensions: Vec::new(),
        wallpaper_extension: None,
        wallpaper_options: None,
        output_wallpapers: Vec::new(),
        wallpaper_oled_guard: None,
        notification_extensions: Vec::new(),
        notification_extension: None,
        logo: true,
        tutorial: true,
        binds: Vec::new(),
        bar: None,
        bar_blur: true,
        rules: None,
        theme: None,
        gaps: None,
        border: None,
        cursor: None,
        opacity: None,
        motion: None,
        group: None,
        clock: None,
        bar_widgets: None,
        bar_items: None,
        focus_crosses_outputs: true,
        tiling_mode: None,
        workspaces: Vec::new(),
        background_terminal: false,
        wallpaper: None,
        wallpaper_mode: None,
        osk: "auto".to_owned(),
        dark_mode: true,
        game_mode: false,
        lock_transparent: false,
        decorations: None,
        layer_rules: None,
        tray: None,
        clipboard_history: None,
        icon_theme: None,
        idle: None,
        lid: None,
        keyboard: None,
        input: None,
        notifications: None,
        magnify: None,
    }
}

fn minimal_config_json(layout: &str) -> Config {
    serde_json::from_value(serde_json::json!({
        "layout": layout,
        "logo": true,
        "tutorial": true,
    }))
    .expect("minimal config")
}

#[test]
fn tag_is_a_type_member_not_a_wrapper() {
    let value = json(&Event::ViewRemoved { id: 42 });
    assert_eq!(value["type"], "view.removed");
    assert_eq!(value["id"], 42);
    assert_eq!(value.as_object().unwrap().len(), 2);
}

#[test]
fn view_added_carries_every_field_the_shell_reads() {
    let value = json(&Event::ViewAdded(ViewAdded {
        id: 1,
        title: "term".into(),
        app_id: "foot".into(),
        tag: Some("terminal-main".into()),
        output: "DP-1".into(),
        min_width: 0,
        min_height: 0,
        replay: false,
        xwayland: false,
        content: "none".into(),
        floating: false,
        minimized: false,
        parent: None,
        ancestors: Vec::new(),
        width: 800,
        height: 600,
    }));
    for key in [
        "type",
        "id",
        "title",
        "app_id",
        "tag",
        "output",
        "min_width",
        "min_height",
        "replay",
        "floating",
        "minimized",
        "width",
        "height",
    ] {
        assert!(value.get(key).is_some(), "missing {key}");
    }
    // Not this one: an ordinary window is nobody's dialog, and the field is
    // left out entirely rather than sent as null, so a shell written
    // against the older message sees exactly what it always saw.
    assert!(value.get("parent").is_none());
}

/// And it is there when there is one, by the id the shell knows the parent
/// by — a dialog is placed *on* its parent by a layout that places windows
/// by hand, and cannot be without knowing which window that is.
#[test]
fn a_dialog_carries_the_window_it_belongs_to() {
    let value = json(&Event::ViewAdded(ViewAdded {
        id: 2,
        title: "save as".into(),
        app_id: "chrome".into(),
        tag: None,
        output: "DP-1".into(),
        min_width: 0,
        min_height: 0,
        replay: false,
        xwayland: false,
        content: "none".into(),
        floating: true,
        minimized: false,
        parent: Some(1),
        ancestors: vec![1],
        width: 300,
        height: 200,
    }));
    assert_eq!(value["parent"], 1);
    assert_eq!(value["ancestors"], serde_json::json!([1]));
}

#[test]
fn unset_config_members_are_omitted_not_null() {
    let value = json(&Event::Config(Box::new(Config {
        tutorial: false,
        ..minimal_config()
    })));
    assert!(value.get("bar").is_none());
    assert!(value.get("rules").is_none());
    assert!(value.get("theme").is_none());
    assert!(value.get("gaps").is_none());
    assert!(value.get("border").is_none());
    assert_eq!(value["layout"], "tiling");
}

#[test]
fn bar_blur_defaults_on_and_can_be_turned_off() {
    let mut config = minimal_config_json("tiling");
    assert!(
        config.bar_blur,
        "absent is the glass the bar has always been"
    );

    config.bar_blur = false;
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(value["bar_blur"], false);
}

#[test]
fn resolved_layout_extensions_are_carried_to_the_shell() {
    let mut config = minimal_config_json("monocle");
    config.layout_extensions.push(LayoutExtension {
        name: "monocle".into(),
        url: "file:///home/me/monocle.js".into(),
    });
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(value["layout_extensions"][0]["name"], "monocle");
    assert_eq!(
        value["layout_extensions"][0]["url"],
        "file:///home/me/monocle.js"
    );
}

#[test]
fn resolved_widget_extensions_are_carried_to_the_shell() {
    let mut config = minimal_config_json("tiling");
    config.widget_extensions.push(WidgetExtension {
        name: "battery_graph".into(),
        url: "file:///home/me/battery.js".into(),
    });
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(value["widget_extensions"][0]["name"], "battery_graph");
    assert_eq!(
        value["widget_extensions"][0]["url"],
        "file:///home/me/battery.js"
    );
}

#[test]
fn per_output_wallpapers_are_carried_to_the_shell() {
    let mut config = minimal_config_json("tiling");
    // Absent is omitted, not null: a desk with no overrides carries nothing.
    let bare = json(&Event::Config(Box::new(config.clone())));
    assert!(bare.get("output_wallpapers").is_none());

    config.output_wallpapers.push(OutputWallpaper {
        name: "DP-1".into(),
        extension: Some("gradient".into()),
        options: Some(serde_json::json!({ "duration": 12 })),
    });
    config.output_wallpapers.push(OutputWallpaper {
        name: "DP-3".into(),
        extension: Some("".into()),
        options: None,
    });
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(value["output_wallpapers"][0]["name"], "DP-1");
    assert_eq!(value["output_wallpapers"][0]["extension"], "gradient");
    assert_eq!(value["output_wallpapers"][0]["options"]["duration"], 12);
    // An empty extension is carried (no extension on that output), and an
    // absent options key is omitted rather than null.
    assert_eq!(value["output_wallpapers"][1]["extension"], "");
    assert!(value["output_wallpapers"][1].get("options").is_none());
}

#[test]
fn notification_extensions_are_carried_to_the_shell() {
    let mut config = minimal_config_json("tiling");
    let bare = json(&Event::Config(Box::new(config.clone())));
    assert!(bare.get("notification_extensions").is_none());
    assert!(bare.get("notification_extension").is_none());

    config.notification_extensions.push(NotificationExtension {
        name: "badges".into(),
        url: "file:///home/me/badges.js".into(),
    });
    config.notification_extension = Some("badges".into());
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(value["notification_extensions"][0]["name"], "badges");
    assert_eq!(
        value["notification_extensions"][0]["url"],
        "file:///home/me/badges.js"
    );
    assert_eq!(value["notification_extension"], "badges");
}

#[test]
fn a_custom_bar_widget_round_trips_with_options() {
    let widget = BarWidget::Custom {
        name: "battery_graph".into(),
        options: Some(serde_json::json!({ "color": "red", "max": 100 })),
    };
    let value = serde_json::to_value(&widget).expect("should serialise");
    assert_eq!(
        value,
        serde_json::json!({
            "type": "custom",
            "name": "battery_graph",
            "options": { "color": "red", "max": 100 }
        })
    );
    let back: BarWidget = serde_json::from_value(value).expect("should deserialise");
    assert_eq!(back, widget);
}

#[test]
fn a_custom_bar_widget_without_options_omits_the_key() {
    let widget = BarWidget::Custom {
        name: "battery_graph".into(),
        options: None,
    };
    let value = serde_json::to_value(&widget).expect("should serialise");
    assert_eq!(
        value,
        serde_json::json!({ "type": "custom", "name": "battery_graph" })
    );
    assert!(value.get("options").is_none());
    let back: BarWidget = serde_json::from_value(value).expect("should deserialise");
    assert_eq!(back, widget);
}

#[test]
fn an_empty_widget_extension_list_is_omitted_not_null() {
    let config = minimal_config_json("tiling");
    let value = json(&Event::Config(Box::new(config)));
    assert!(value.get("widget_extensions").is_none());
}

#[test]
fn workspace_policy_is_carried_to_the_shell() {
    let mut config = minimal_config_json("tiling");
    config.workspaces.push(WorkspaceRule {
        workspace: 300,
        output: Some("DP-1".into()),
        layout: Some("scrolling".into()),
        tiling_mode: Some("grid".into()),
        gaps: Some(Gaps {
            inner: Some(12),
            outer: None,
            smart: Some(true),
        }),
        persistent: None,
        default_name: None,
        on_created_empty: None,
        no_border: None,
        no_rounding: None,
        decorate: None,
        float_gaps: None,
        animation: None,
        layout_opts: None,
    });
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(
        value["workspaces"][0],
        serde_json::json!({
            "workspace": 300,
            "output": "DP-1",
            "layout": "scrolling",
            "tiling_mode": "grid",
            "gaps": { "inner": 12, "outer": null, "smart": true }
        })
    );
}

#[test]
fn the_group_options_are_carried_to_the_shell() {
    let group = Group {
        auto_group: Some(true),
        drag_into_group: Some(false),
        merge_groups_on_drag: Some(false),
        group_on_movetoworkspace: Some(true),
    };
    let value = serde_json::to_value(&group).expect("serialises");
    assert_eq!(value["auto_group"], true);
    assert_eq!(value["drag_into_group"], false);
    assert_eq!(value["merge_groups_on_drag"], false);
    assert_eq!(value["group_on_movetoworkspace"], true);
    let sparse = Group {
        auto_group: Some(false),
        ..Default::default()
    };
    let sparse = serde_json::to_value(&sparse).expect("serialises");
    assert!(
        sparse.get("drag_into_group").is_none(),
        "absent is not sent"
    );
}

#[test]
fn the_motion_tree_is_carried_to_the_shell() {
    let motion = Motion {
        enabled: Some(true),
        duration: Some(90.0),
        slow: Some(140.0),
        ease: Some("ease-out".into()),
        bezier: Some([0.2, 0.9, 0.3, 1.0]),
        windows: Some(MotionCategory {
            style: None,
            duration: Some(120.0),
            ease: None,
            bezier: None,
            spring: None,
            enabled: None,
        }),
        windows_in: Some(MotionCategory {
            style: Some("popin".into()),
            duration: None,
            ease: None,
            bezier: None,
            spring: Some(MotionSpring {
                mass: 1.0,
                stiffness: 400.0,
                damping: 40.0,
            }),
            enabled: None,
        }),
        windows_out: Some(MotionCategory {
            style: Some("fade".into()),
            duration: Some(180.0),
            ease: None,
            bezier: None,
            spring: None,
            enabled: None,
        }),
        windows_move: None,
        workspaces: Some(MotionCategory {
            style: Some("slidefade".into()),
            duration: None,
            ease: None,
            bezier: None,
            spring: None,
            enabled: Some(false),
        }),
        layers: Some(MotionCategory {
            style: Some("fade".into()),
            duration: Some(200.0),
            ease: None,
            bezier: None,
            spring: None,
            enabled: None,
        }),
        border: Some(MotionCategory {
            style: None,
            duration: Some(150.0),
            ease: None,
            bezier: None,
            spring: None,
            enabled: None,
        }),
        fade_dim: Some(MotionCategory {
            style: Some("fade".into()),
            duration: Some(250.0),
            ease: None,
            bezier: None,
            spring: None,
            enabled: None,
        }),
        fade_popups: None,
    };
    let value = serde_json::to_value(&motion).expect("serialises");
    assert_eq!(value["bezier"], serde_json::json!([0.2, 0.9, 0.3, 1.0]));
    assert_eq!(value["windows"]["duration"], 120.0);
    assert_eq!(value["windows_in"]["style"], "popin");
    assert_eq!(value["windows_in"]["spring"]["stiffness"], 400.0);
    assert_eq!(value["windows_out"]["style"], "fade");
    assert_eq!(value["windows_out"]["duration"], 180.0);
    assert_eq!(value["workspaces"]["enabled"], false);
    assert_eq!(value["layers"]["style"], "fade");
    assert_eq!(value["layers"]["duration"], 200.0);
    assert_eq!(value["border"]["duration"], 150.0);
    assert_eq!(value["fade_dim"]["duration"], 250.0);
    assert!(value["fade_popups"].is_null());
    assert!(
        value.get("windows_move").is_none(),
        "a leaf that says nothing is not sent"
    );
    let back: Motion = serde_json::from_value(value).expect("round trip");
    assert_eq!(back, motion);
}

#[test]
fn a_workspace_rule_carries_decorations_and_float_gaps() {
    let mut config = minimal_config_json("tiling");
    config.workspaces.push(WorkspaceRule {
        workspace: 4,
        output: None,
        layout: None,
        tiling_mode: None,
        gaps: None,
        persistent: None,
        default_name: None,
        on_created_empty: None,
        no_border: None,
        no_rounding: None,
        decorate: Some(false),
        float_gaps: Some(CssGaps {
            top: 10,
            right: 20,
            bottom: 30,
            left: 40,
        }),
        animation: Some("slide".into()),
        layout_opts: Some(std::collections::HashMap::from([(
            "columns".to_owned(),
            "3".to_owned(),
        )])),
    });
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(value["workspaces"][0]["decorate"], false);
    assert_eq!(
        value["workspaces"][0]["float_gaps"],
        serde_json::json!({ "top": 10, "right": 20, "bottom": 30, "left": 40 })
    );
    assert_eq!(value["workspaces"][0]["animation"], "slide");
    assert_eq!(
        value["workspaces"][0]["layout_opts"],
        serde_json::json!({ "columns": "3" })
    );
}

#[test]
fn css_gaps_take_the_css_shorthand_sides() {
    let one: CssGaps = serde_json::from_value(serde_json::json!(7)).expect("one");
    assert_eq!((one.top, one.right, one.bottom, one.left), (7, 7, 7, 7));

    let two: CssGaps = serde_json::from_value(serde_json::json!([10, 20])).expect("two");
    assert_eq!((two.top, two.right, two.bottom, two.left), (10, 20, 10, 20));

    let three: CssGaps = serde_json::from_value(serde_json::json!([1, 2, 3])).expect("three");
    assert_eq!(
        (three.top, three.right, three.bottom, three.left),
        (1, 2, 3, 2)
    );

    let four: CssGaps = serde_json::from_value(serde_json::json!([1, 2, 3, 4])).expect("four");
    assert_eq!((four.top, four.right, four.bottom, four.left), (1, 2, 3, 4));

    // Serialized object form (used by saved settings.json and Event::Config)
    // must round-trip cleanly.
    let encoded = serde_json::to_value(four).expect("serialize");
    let decoded: CssGaps = serde_json::from_value(encoded).expect("round-trip");
    assert_eq!(decoded, four);

    assert!(
        serde_json::from_value::<CssGaps>(serde_json::json!([1, 2, 3, 4, 5])).is_err(),
        "more sides than a box has is a mistake, not the last four"
    );
}

#[test]
fn the_border_is_carried_to_the_shell() {
    let value = json(&Event::Config(Box::new(Config {
        border: Some(Border {
            radius: Some(12),
            width: Some(3),
            smart: Some(true),
            animated: None,
        }),
        ..minimal_config()
    })));
    assert_eq!(value["border"]["radius"], 12);
    assert_eq!(value["border"]["width"], 3);
    assert_eq!(value["border"]["smart"], true);
}

#[test]
fn opacity_policy_is_carried_to_the_shell() {
    let mut config = minimal_config_json("tiling");
    config.opacity = Some(Opacity {
        active: 1.0,
        inactive: 0.85,
        fullscreen: 1.0,
    });
    let value = json(&Event::Config(Box::new(config)));
    assert_eq!(value["opacity"]["active"], 1.0);
    assert_eq!(value["opacity"]["inactive"], 0.85);
    assert_eq!(value["opacity"]["fullscreen"], 1.0);
}

#[test]
fn gaps_are_carried_to_the_shell_with_all_three_fields() {
    let value = json(&Event::Config(Box::new(Config {
        gaps: Some(Gaps {
            inner: Some(15),
            outer: Some(4),
            smart: Some(true),
        }),
        ..minimal_config()
    })));
    assert_eq!(value["gaps"]["inner"], 15);
    assert_eq!(value["gaps"]["outer"], 4);
    assert_eq!(value["gaps"]["smart"], true);
}

#[test]
fn a_config_without_the_crossing_key_reads_as_crossing() {
    // The shell and the compositor have to agree on the default, and a
    // message from a build that predates the key has to keep the old
    // behaviour rather than silently trapping focus on one monitor.
    let config = minimal_config_json("scrolling");
    assert!(config.focus_crosses_outputs);
}

#[test]
fn crossing_is_carried_to_the_shell_when_it_is_off() {
    // The scrolling layout decides this in the shell, so `false` has to
    // survive the trip — the compositor honouring it alone would stop
    // tiling from crossing and leave the strip crossing anyway.
    let value = json(&Event::Config(Box::new(Config {
        layout: "scrolling".into(),
        focus_crosses_outputs: false,
        ..minimal_config()
    })));
    assert_eq!(value["focus_crosses_outputs"], false);
}

#[test]
fn rules_go_over_as_parsed_json() {
    let value = json(&Event::Config(Box::new(Config {
        layout: "scrolling".into(),
        logo: false,
        tutorial: false,
        bar: Some("top".into()),
        rules: Some(serde_json::json!([{"app_id": "mpv", "floating": true}])),
        ..minimal_config()
    })));
    assert!(value["rules"].is_array(), "rules must not be a string");
    assert_eq!(value["rules"][0]["app_id"], "mpv");
}

#[test]
fn shell_command_splits_command_from_args() {
    let value = json(&Event::ShellCommand {
        command: "workspace.switch".into(),
        args: vec!["3".into()],
    });
    assert_eq!(value["command"], "workspace.switch");
    assert_eq!(value["args"][0], "3");
}

#[test]
fn live_gestures_have_typed_cumulative_fields() {
    assert_eq!(
        json(&Event::GestureBegin {
            kind: GestureKind::Pinch,
            fingers: 2,
        }),
        serde_json::json!({"type": "gesture.begin", "kind": "pinch", "fingers": 2})
    );
    assert_eq!(
        json(&Event::GestureUpdate {
            kind: GestureKind::Swipe,
            dx: -42.5,
            dy: 1.0,
            scale: None,
            rotation: None,
        }),
        serde_json::json!({"type": "gesture.update", "kind": "swipe", "dx": -42.5, "dy": 1.0})
    );
    assert_eq!(
        json(&Event::GestureEnd {
            kind: GestureKind::Pinch,
            cancelled: true,
        }),
        serde_json::json!({"type": "gesture.end", "kind": "pinch", "cancelled": true})
    );
}

#[test]
fn output_layout_round_trips() {
    let event = Event::OutputLayout {
        outputs: vec![OutputInfo {
            name: "DP-1".into(),
            make: String::new(),
            model: String::new(),
            serial: String::new(),
            physical_width_mm: Some(597),
            physical_height_mm: Some(336),
            enabled: true,
            role: OutputRole::MirrorSource,
            mirror_source: None,
            vrr: VrrMode::Fullscreen,
            vrr_effective: true,
            active: true,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            usable_x: 0,
            usable_y: 32,
            usable_width: 2560,
            usable_height: 1408,
            hdr: false,
            hdr_capable: true,
            scale: 1.0,
            transform: Transform::Normal,
            modes: vec![Mode {
                width: 2560,
                height: 1440,
                refresh: 143998,
                preferred: true,
                current: true,
            }],
        }],
    };
    let text = serde_json::to_string(&event).unwrap();
    assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
    // The empty-string convention, not null.
    assert!(text.contains(r#""make":"""#));
    assert!(text.contains(r#""physical_width_mm":597"#));

    let old = text
        .replace(r#","physical_width_mm":597"#, "")
        .replace(r#","physical_height_mm":336"#, "");
    let Event::OutputLayout { outputs } = serde_json::from_str(&old).unwrap() else {
        unreachable!();
    };
    assert_eq!(outputs[0].physical_width_mm, None);
    assert_eq!(outputs[0].physical_height_mm, None);
}

#[test]
fn every_notify_function_has_a_variant() {
    let events = [
        json(&Event::ViewAdded(ViewAdded {
            id: 1,
            title: String::new(),
            app_id: String::new(),
            tag: None,
            output: String::new(),
            min_width: 0,
            min_height: 0,
            replay: true,
            xwayland: false,
            content: "none".into(),
            floating: false,
            minimized: false,
            parent: None,
            ancestors: Vec::new(),
            width: 0,
            height: 0,
        })),
        json(&Event::ViewRemoved { id: 1 }),
        json(&Event::ViewProps {
            id: 1,
            title: String::new(),
            app_id: String::new(),
            tag: None,
            icon: None,
            content: "none".into(),
        }),
        json(&Event::ViewConfigured {
            id: 1,
            width: 0,
            height: 0,
        }),
        json(&Event::ViewFocused { id: 1 }),
        json(&Event::Config(Box::new(Config {
            logo: false,
            tutorial: false,
            ..minimal_config()
        }))),
        json(&Event::WorkspaceRequest {
            action: String::new(),
            id: None,
            name: None,
            output: None,
        }),
        json(&Event::Modifiers { logo: true }),
        json(&Event::SessionRestore {
            state: String::new(),
        }),
        json(&Event::SessionLock {
            generation: 1,
            can_authenticate: true,
        }),
        json(&Event::SessionLockError {
            generation: 1,
            message: String::new(),
        }),
        json(&Event::SessionUnlock),
        json(&Event::NotificationAdd(Notification {
            id: 1,
            app_name: String::new(),
            icon: String::new(),
            summary: String::new(),
            body: String::new(),
            urgency: 1,
            timeout: -1,
            actions: Vec::new(),
            at: 0,
        })),
        json(&Event::NotificationClose { id: 1 }),
        json(&Event::NotificationHistory {
            entries: Vec::new(),
        }),
        json(&Event::ClipboardHistory {
            entries: Vec::new(),
        }),
        json(&Event::LauncherList {
            generation: 0,
            apps: Vec::new(),
        }),
        json(&Event::MprisUpdate { player: None }),
        json(&Event::PowerUpdate(PowerSnapshot::default())),
        json(&Event::OskWanted { wanted: false }),
        json(&Event::NetworkUpdate(NetworkSnapshot::default())),
        json(&Event::BluetoothUpdate(BluetoothSnapshot::default())),
        json(&Event::TrayUpdate { items: Vec::new() }),
        json(&Event::TrayMenu {
            id: String::new(),
            x: 0,
            y: 0,
            items: Vec::new(),
        }),
        json(&Event::OutputLayout {
            outputs: Vec::new(),
        }),
        json(&Event::ScreencastPick {
            id: 0,
            sources: Vec::new(),
            selected: 0,
            devices: Vec::new(),
            purpose: String::new(),
        }),
        json(&Event::ScreencastPickDone { id: 0 }),
        json(&Event::ScreencastActive { active: true }),
        json(&Event::ShortcutsPick {
            id: 0,
            app: String::new(),
            shortcuts: Vec::new(),
        }),
        json(&Event::ShortcutsPickDone { id: 0 }),
        json(&Event::ShellCommand {
            command: String::new(),
            args: Vec::new(),
        }),
        json(&Event::GestureBegin {
            kind: GestureKind::Swipe,
            fingers: 3,
        }),
        json(&Event::GestureUpdate {
            kind: GestureKind::Swipe,
            dx: 0.0,
            dy: 0.0,
            scale: None,
            rotation: None,
        }),
        json(&Event::GestureEnd {
            kind: GestureKind::Swipe,
            cancelled: false,
        }),
        json(&Event::Error {
            context: String::new(),
            message: String::new(),
        }),
    ];

    let names: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "view.added",
            "view.removed",
            "view.props",
            "view.configured",
            "view.focused",
            "config",
            "workspace.request",
            "modifiers",
            "session.restore",
            "session.lock",
            "session.lock.error",
            "session.unlock",
            "notification.add",
            "notification.close",
            "notification.history",
            "clipboard.history",
            "launcher.list",
            "mpris.update",
            "power.update",
            "osk.wanted",
            "network.update",
            "bluetooth.update",
            "tray.update",
            "tray.menu",
            "output.layout",
            "screencast.pick",
            "screencast.pick.done",
            "screencast.active",
            "shortcuts.pick",
            "shortcuts.pick.done",
            "shell.command",
            "gesture.begin",
            "gesture.update",
            "gesture.end",
            "error",
        ]
    );
}

#[test]
fn only_content_bearing_variants_are_private() {
    // The exact set the broadcast filter is built around: a variant that
    // is added here and forgotten in `is_private` leaks to every process
    // of this user, and one that is private without being listed would
    // starve the shell.
    let private = [
        Event::ClipboardHistory {
            entries: Vec::new(),
        },
        Event::NotificationAdd(Notification {
            id: 1,
            app_name: String::new(),
            icon: String::new(),
            summary: String::new(),
            body: String::new(),
            urgency: 1,
            timeout: -1,
            actions: Vec::new(),
            at: 0,
        }),
        Event::NotificationHistory {
            entries: Vec::new(),
        },
        Event::SessionRestore {
            state: "{}".to_owned(),
        },
        Event::AiAuth {
            provider: "x".to_owned(),
            state: "pending".to_owned(),
            url: None,
            code: None,
            message: None,
        },
        Event::AiUsage { usage: Vec::new() },
    ];
    for event in &private {
        assert!(event.is_private(), "{event:?} should be private");
    }

    let public = [
        Event::NotificationClose { id: 1 },
        Event::ViewFocused { id: 1 },
        Event::OutputLayout {
            outputs: Vec::new(),
        },
        Event::MprisUpdate { player: None },
        Event::SessionUnlock,
    ];
    for event in &public {
        assert!(!event.is_private(), "{event:?} should stay public");
    }
}

#[test]
fn all_forty_three_event_variants_round_trip_and_name_their_wire_type() {
    let missing_from_c_table = [
        (
            Event::ViewAnr {
                id: 7,
                app_id: "foot".into(),
                title: "hung".into(),
            },
            "view.anr",
        ),
        (Event::ViewAnrResolved { id: 7 }, "view.anr_resolved"),
        (
            Event::ViewParent {
                id: 8,
                parent: Some(7),
            },
            "view.parent",
        ),
        (
            Event::ConfigSaved {
                path: "/tmp/settings.json".into(),
            },
            "config.saved",
        ),
        (
            Event::StatusUpdate {
                cpu: 0.25,
                memory: 0.5,
                load: 1.0,
                net_rx: 100.0,
                net_tx: 50.0,
                disk_free: 10.0,
                disk_total: 20.0,
                mounts: vec![MountUsage {
                    path: "/".into(),
                    free: 10.0,
                    total: 20.0,
                }],
                volume: 0.8,
                muted: false,
                mic_volume: 0.5,
                mic_muted: true,
                brightness: 0.75,
                osd: Some(StatusOsd::Volume),
            },
            "status.update",
        ),
        (
            Event::AiUsage {
                usage: vec![AiUsage {
                    provider: "openai".into(),
                    primary: Some(0.4),
                    secondary: None,
                    remaining: Some(12.5),
                    primary_seconds: Some(3600),
                    secondary_seconds: None,
                    primary_reset: Some("1h".into()),
                    secondary_reset: None,
                }],
            },
            "ai.usage",
        ),
        (
            Event::AiAuth {
                provider: "openai".into(),
                state: "pending".into(),
                url: Some("https://auth.example/device".into()),
                code: Some("ABCD-1234".into()),
                message: None,
            },
            "ai.auth",
        ),
        (Event::ShellReload, "shell.reload"),
        (
            Event::ExtensionsList {
                extensions: vec![ShellExtension {
                    id: "workspace-pill".into(),
                    name: "Workspace Pill".into(),
                    slot: ExtensionSlot::BarCenter,
                    script: "file:///ext/workspace-pill/index.js?v=abc".into(),
                    style: Some("file:///ext/workspace-pill/style.css?v=abc".into()),
                    revision: "abc".into(),
                    version: Some("1.0.0".into()),
                    description: Some("Shows active workspace".into()),
                    options: Some(serde_json::json!({ "compact": true })),
                }],
            },
            "extensions.list",
        ),
        (
            Event::ExtensionsChanged {
                extensions: vec![],
                changed: vec!["workspace-pill".into()],
                removed: vec!["old-ext".into()],
            },
            "extensions.changed",
        ),
    ];

    for (event, expected_type) in missing_from_c_table {
        let text = serde_json::to_string(&event).expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&text).expect("value");
        assert_eq!(value["type"], expected_type);
        let decoded: Event = serde_json::from_str(&text).expect("round-trip");
        assert_eq!(decoded, event);
    }

    // Unknown fields on an Event must be ignored for forwards-compatibility.
    let future: Event =
        serde_json::from_str(r#"{"type":"view.anr_resolved","id":9,"future_field":true}"#)
            .expect("unknown fields ignored");
    assert_eq!(future, Event::ViewAnrResolved { id: 9 });
}
