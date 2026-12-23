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
        extensions: None,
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
        rect: None,
        pid: None,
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
    // Not these: an ordinary window is nobody's dialog, and the trusted-only
    // addressing fields are left out entirely rather than sent as null, so a
    // shell or untrusted reader sees exactly what it always saw.
    assert!(value.get("parent").is_none());
    assert!(value.get("rect").is_none());
    assert!(value.get("pid").is_none());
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
        rect: Some(crate::geometry::Box::new(20, 70, 300, 200)),
        pid: Some(4242),
    }));
    assert_eq!(value["parent"], 1);
    assert_eq!(value["ancestors"], serde_json::json!([1]));
    assert_eq!(
        value["rect"],
        serde_json::json!({"x": 20, "y": 70, "width": 300, "height": 200})
    );
    assert_eq!(value["pid"], 4242);
    let decoded: Event = serde_json::from_value(value).expect("round-trip");
    assert_eq!(
        decoded,
        Event::ViewAdded(ViewAdded {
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
            rect: Some(crate::geometry::Box::new(20, 70, 300, 200)),
            pid: Some(4242),
        })
    );
}

/// JSON written before `rect` and `pid` existed still parses, and the new
/// fields stay absent rather than turning into null.
#[test]
fn view_added_from_before_rect_and_pid_still_parses() {
    let old = r#"{"type":"view.added","id":3,"title":"term","app_id":"foot","output":"DP-1","min_width":0,"min_height":0,"replay":true,"floating":false,"width":640,"height":480}"#;
    let Event::ViewAdded(added) = serde_json::from_str(old).expect("old shape parses") else {
        panic!("wrong event");
    };
    assert_eq!(added.rect, None);
    assert_eq!(added.pid, None);
    let encoded = serde_json::to_string(&Event::ViewAdded(added)).expect("serialize");
    assert!(
        !encoded.contains(",null"),
        "the new optional fields must be omitted, not null: {encoded}"
    );
    assert!(!encoded.contains("\"rect\""));
    assert!(!encoded.contains("\"pid\""));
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
            "gaps": { "inner": 12, "smart": true }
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
            rect: None,
            pid: None,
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
        json(&Event::TrayMenuClosed { id: String::new() }),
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
            "tray.menu.closed",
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
fn all_event_variants_round_trip_and_name_their_wire_type() {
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

// ---------------------------------------------------------------------------
// Table-driven pin of every Event variant: wire name, exact serialised
// shape (including which optional fields are omitted rather than sent as
// null / ""), and round-trip back to the same value. The table is checked
// against `schema::event_variants()` so a variant added to the enum without
// a row here fails, and against the `type` names documented in docs/ipc.md
// so a serde rename drifting from the docs fails.
// ---------------------------------------------------------------------------

fn table_notification() -> Notification {
    Notification {
        id: 5,
        app_name: "mpv".into(),
        icon: "mpv".into(),
        summary: "Now playing".into(),
        body: "Track".into(),
        urgency: 1,
        timeout: -1,
        actions: vec![NotificationAction {
            key: "open".into(),
            label: "Open".into(),
        }],
        at: 1_700_000_000,
    }
}

fn table_output_info() -> OutputInfo {
    OutputInfo {
        name: "DP-1".into(),
        make: "".into(),
        model: "".into(),
        serial: "".into(),
        physical_width_mm: None,
        physical_height_mm: None,
        enabled: true,
        role: OutputRole::Desktop,
        mirror_source: None,
        vrr: VrrMode::Off,
        vrr_effective: false,
        active: false,
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        usable_x: 0,
        usable_y: 0,
        usable_width: 1920,
        usable_height: 1080,
        hdr: false,
        hdr_capable: false,
        scale: 1.0,
        transform: Transform::Normal,
        modes: Vec::new(),
    }
}

/// One row per `Event` variant. `expected` is the exact JSON the variant
/// must serialise to; `omitted` lists keys that must be absent (the
/// omit-rather-than-null / omit-rather-than-empty convention).
struct EventCase {
    event: Event,
    expected: serde_json::Value,
    omitted: &'static [&'static str],
}

fn event_table() -> Vec<EventCase> {
    vec![
        EventCase {
            event: Event::ViewAdded(ViewAdded {
                id: 1,
                title: "term".into(),
                app_id: "foot".into(),
                tag: None,
                output: "DP-1".into(),
                min_width: 10,
                min_height: 20,
                replay: true,
                xwayland: true,
                content: "video".into(),
                floating: true,
                minimized: true,
                parent: None,
                ancestors: vec![9],
                width: 800,
                height: 600,
                rect: None,
                pid: None,
            }),
            expected: serde_json::json!({
                "type": "view.added", "id": 1, "title": "term", "app_id": "foot",
                "output": "DP-1", "min_width": 10, "min_height": 20, "replay": true,
                "xwayland": true, "content": "video", "floating": true,
                "minimized": true, "ancestors": [9], "width": 800, "height": 600,
            }),
            omitted: &["tag", "parent", "rect", "pid"],
        },
        EventCase {
            event: Event::ViewRemoved { id: 42 },
            expected: serde_json::json!({ "type": "view.removed", "id": 42 }),
            omitted: &[],
        },
        // app_id/title are `#[serde(default)]` only: always serialised.
        EventCase {
            event: Event::ViewAnr {
                id: 7,
                app_id: String::new(),
                title: String::new(),
            },
            expected: serde_json::json!({
                "type": "view.anr", "id": 7, "app_id": "", "title": "",
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ViewAnrResolved { id: 7 },
            expected: serde_json::json!({ "type": "view.anr_resolved", "id": 7 }),
            omitted: &[],
        },
        EventCase {
            event: Event::ViewProps {
                id: 3,
                title: "Editor".into(),
                app_id: "code".into(),
                tag: None,
                icon: None,
                content: "none".into(),
            },
            expected: serde_json::json!({
                "type": "view.props", "id": 3, "title": "Editor", "app_id": "code",
                "content": "none",
            }),
            omitted: &["tag", "icon"],
        },
        // Unparenting is the same message with `parent` absent.
        EventCase {
            event: Event::ViewParent {
                id: 8,
                parent: None,
            },
            expected: serde_json::json!({ "type": "view.parent", "id": 8 }),
            omitted: &["parent"],
        },
        EventCase {
            event: Event::ViewParent {
                id: 8,
                parent: Some(7),
            },
            expected: serde_json::json!({ "type": "view.parent", "id": 8, "parent": 7 }),
            omitted: &[],
        },
        EventCase {
            event: Event::ViewConfigured {
                id: 2,
                width: 640,
                height: 480,
            },
            expected: serde_json::json!({
                "type": "view.configured", "id": 2, "width": 640, "height": 480,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ViewFocused { id: 0 },
            expected: serde_json::json!({ "type": "view.focused", "id": 0 }),
            omitted: &[],
        },
        EventCase {
            event: Event::SnapshotComplete(SnapshotComplete {
                seq: 3,
                focused: 7,
                full: true,
            }),
            expected: serde_json::json!({
                "type": "viewport.snapshot.complete", "seq": 3, "focused": 7, "full": true,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::SnapshotComplete(SnapshotComplete {
                seq: 4,
                focused: 0,
                full: false,
            }),
            expected: serde_json::json!({
                "type": "viewport.snapshot.complete", "seq": 4, "focused": 0, "full": false,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::WorkspaceRequest {
                action: "assign".into(),
                id: Some("2".into()),
                name: None,
                output: None,
            },
            expected: serde_json::json!({
                "type": "workspace.request", "action": "assign", "id": "2",
            }),
            omitted: &["name", "output"],
        },
        EventCase {
            event: Event::WorkspaceRequest {
                action: "create".into(),
                id: None,
                name: Some("two".into()),
                output: Some("DP-1".into()),
            },
            expected: serde_json::json!({
                "type": "workspace.request", "action": "create",
                "name": "two", "output": "DP-1",
            }),
            omitted: &["id"],
        },
        EventCase {
            event: Event::Config(Box::new(minimal_config())),
            expected: serde_json::json!({
                "type": "config", "layout": "tiling", "logo": true,
                "tutorial": true, "focus_crosses_outputs": true,
                "osk": "auto", "dark_mode": true, "game_mode": false,
                "lock_transparent": false, "bar_blur": true,
            }),
            omitted: &[
                "binds",
                "workspaces",
                "background_terminal",
                "layout_extensions",
                "widget_extensions",
                "wallpaper_extensions",
                "wallpaper_extension",
                "wallpaper_options",
                "output_wallpapers",
                "wallpaper_oled_guard",
                "notification_extensions",
                "notification_extension",
                "bar",
                "rules",
                "theme",
                "gaps",
                "border",
                "cursor",
                "opacity",
                "motion",
                "group",
                "clock",
                "bar_widgets",
                "bar_items",
                "tiling_mode",
                "wallpaper",
                "wallpaper_mode",
                "decorations",
                "layer_rules",
                "tray",
                "clipboard_history",
                "icon_theme",
                "idle",
                "lid",
                "keyboard",
                "input",
                "notifications",
                "magnify",
            ],
        },
        EventCase {
            event: Event::ConfigSaved {
                path: "/home/me/.config/viewport/settings.json".into(),
            },
            expected: serde_json::json!({
                "type": "config.saved",
                "path": "/home/me/.config/viewport/settings.json",
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::Modifiers { logo: true },
            expected: serde_json::json!({ "type": "modifiers", "logo": true }),
            omitted: &[],
        },
        EventCase {
            event: Event::SessionRestore {
                state: "{\"tree\":{}}".into(),
            },
            expected: serde_json::json!({
                "type": "session.restore", "state": "{\"tree\":{}}",
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::SessionLockState { locked: true },
            expected: serde_json::json!({
                "type": "session.lock.state", "locked": true,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::SessionLock {
                generation: 9,
                can_authenticate: false,
            },
            expected: serde_json::json!({
                "type": "session.lock", "generation": 9, "can_authenticate": false,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::SessionLockError {
                generation: 9,
                message: "Account expired".into(),
            },
            expected: serde_json::json!({
                "type": "session.lock.error", "generation": 9,
                "message": "Account expired",
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::SessionUnlock,
            expected: serde_json::json!({ "type": "session.unlock" }),
            omitted: &[],
        },
        EventCase {
            event: Event::NotificationAdd(table_notification()),
            expected: serde_json::json!({
                "type": "notification.add", "id": 5, "app_name": "mpv",
                "icon": "mpv", "summary": "Now playing", "body": "Track",
                "urgency": 1, "timeout": -1,
                "actions": [{ "key": "open", "label": "Open" }],
                "at": 1_700_000_000u64,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::NotificationClose { id: 5 },
            expected: serde_json::json!({ "type": "notification.close", "id": 5 }),
            omitted: &[],
        },
        EventCase {
            event: Event::NotificationHistory {
                entries: vec![table_notification()],
            },
            expected: serde_json::json!({
                "type": "notification.history",
                "entries": [{
                    "id": 5, "app_name": "mpv", "icon": "mpv",
                    "summary": "Now playing", "body": "Track", "urgency": 1,
                    "timeout": -1,
                    "actions": [{ "key": "open", "label": "Open" }],
                    "at": 1_700_000_000u64,
                }],
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::TrayUpdate {
                items: vec![TrayItem {
                    id: "org.kde.StatusNotifierItem-1/1".into(),
                    title: "Player".into(),
                    status: "active".into(),
                    icon: String::new(),
                    tooltip: String::new(),
                    is_menu: false,
                    has_menu: false,
                }],
            },
            expected: serde_json::json!({
                "type": "tray.update",
                "items": [{
                    "id": "org.kde.StatusNotifierItem-1/1", "title": "Player",
                    "status": "active", "is_menu": false,
                }],
            }),
            omitted: &["icon", "tooltip", "has_menu"],
        },
        EventCase {
            event: Event::TrayMenu {
                id: "item-1".into(),
                x: 10,
                y: 20,
                items: vec![TrayMenuItem {
                    id: 3,
                    label: "Play".into(),
                    kind: "standard".into(),
                    enabled: true,
                    toggle: String::new(),
                    checked: false,
                    icon: String::new(),
                    children: Vec::new(),
                }],
            },
            expected: serde_json::json!({
                "type": "tray.menu", "id": "item-1", "x": 10, "y": 20,
                "items": [{
                    "id": 3, "label": "Play", "kind": "standard", "enabled": true,
                }],
            }),
            omitted: &["toggle", "checked", "icon", "children"],
        },
        EventCase {
            event: Event::TrayMenuClosed {
                id: "item-1".into(),
            },
            expected: serde_json::json!({
                "type": "tray.menu.closed", "id": "item-1",
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ClipboardHistory {
                entries: vec![ClipboardEntry {
                    id: 2,
                    text: "copied".into(),
                }],
            },
            expected: serde_json::json!({
                "type": "clipboard.history",
                "entries": [{ "id": 2, "text": "copied" }],
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::LauncherList {
                generation: 4,
                apps: vec![LauncherApp {
                    id: 1,
                    name: "Firefox".into(),
                    icon: String::new(),
                    detail: String::new(),
                }],
            },
            expected: serde_json::json!({
                "type": "launcher.list", "generation": 4,
                "apps": [{ "id": 1, "name": "Firefox" }],
            }),
            omitted: &[],
        },
        // Absent player takes the widget off the bar: the key is omitted,
        // never sent as null.
        EventCase {
            event: Event::MprisUpdate { player: None },
            expected: serde_json::json!({ "type": "mpris.update" }),
            omitted: &["player"],
        },
        EventCase {
            event: Event::MprisUpdate {
                player: Some(MprisPlayer {
                    id: "mpv".into(),
                    title: "Song".into(),
                    artist: "Singer".into(),
                    album: String::new(),
                    status: "playing".into(),
                    art: String::new(),
                    can_go_next: true,
                    can_go_previous: false,
                    can_pause: true,
                    can_play: true,
                }),
            },
            expected: serde_json::json!({
                "type": "mpris.update",
                "player": {
                    "id": "mpv", "title": "Song", "artist": "Singer",
                    "status": "playing", "can_go_next": true,
                    "can_go_previous": false, "can_pause": true, "can_play": true,
                },
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::PowerUpdate(PowerSnapshot {
                batteries: vec![PowerBattery {
                    percentage: 81.0,
                    state: "discharging".into(),
                    time_to_empty: None,
                    time_to_full: None,
                }],
                on_battery: true,
                lid_closed: false,
                profile: None,
                profiles: vec!["balanced".into()],
            }),
            expected: serde_json::json!({
                "type": "power.update",
                "batteries": [{
                    "percentage": 81.0, "state": "discharging",
                }],
                "on_battery": true, "lid_closed": false,
                "profiles": ["balanced"],
            }),
            omitted: &["profile"],
        },
        EventCase {
            event: Event::PowerUpdate(PowerSnapshot::default()),
            expected: serde_json::json!({
                "type": "power.update", "on_battery": false, "lid_closed": false,
            }),
            omitted: &["batteries", "profile", "profiles"],
        },
        EventCase {
            event: Event::OskWanted { wanted: true },
            expected: serde_json::json!({ "type": "osk.wanted", "wanted": true }),
            omitted: &[],
        },
        EventCase {
            event: Event::NetworkUpdate(NetworkSnapshot {
                available: true,
                wireless: true,
                enabled: true,
                scanning: false,
                state: "connected".into(),
                wired: false,
                ssid: Some("Home".into()),
                access_points: vec![AccessPoint {
                    ssid: "Home".into(),
                    strength: 90,
                    security: "wpa2".into(),
                    known: true,
                    active: true,
                }],
                error: None,
            }),
            expected: serde_json::json!({
                "type": "network.update", "available": true, "wireless": true,
                "enabled": true, "scanning": false, "state": "connected",
                "wired": false, "ssid": "Home",
                "access_points": [{
                    "ssid": "Home", "strength": 90, "security": "wpa2",
                    "known": true, "active": true,
                }],
            }),
            omitted: &["error"],
        },
        EventCase {
            event: Event::BluetoothUpdate(BluetoothSnapshot {
                available: true,
                powered: true,
                discovering: false,
                adapter: "laptop".into(),
                devices: vec![BluetoothDevice {
                    address: "AA:BB:CC:DD:EE:FF".into(),
                    name: "Headset".into(),
                    icon: "audio-headphones".into(),
                    paired: true,
                    trusted: true,
                    connected: true,
                    rssi: Some(-55),
                }],
                error: None,
            }),
            expected: serde_json::json!({
                "type": "bluetooth.update", "available": true, "powered": true,
                "discovering": false, "adapter": "laptop",
                "devices": [{
                    "address": "AA:BB:CC:DD:EE:FF", "name": "Headset",
                    "icon": "audio-headphones", "paired": true,
                    "trusted": true, "connected": true, "rssi": -55,
                }],
            }),
            omitted: &["error"],
        },
        // mounts/osd omitted on an ordinary periodic sample; the -1.0
        // "unavailable" convention is always serialised, never absent.
        EventCase {
            event: Event::StatusUpdate {
                cpu: -1.0,
                memory: -1.0,
                load: 0.5,
                net_rx: 0.0,
                net_tx: 0.0,
                disk_free: 100.0,
                disk_total: 200.0,
                mounts: Vec::new(),
                volume: -1.0,
                muted: false,
                mic_volume: -1.0,
                mic_muted: false,
                brightness: -1.0,
                osd: None,
            },
            expected: serde_json::json!({
                "type": "status.update", "cpu": -1.0, "memory": -1.0,
                "load": 0.5, "net_rx": 0.0, "net_tx": 0.0,
                "disk_free": 100.0, "disk_total": 200.0,
                "volume": -1.0, "muted": false, "mic_volume": -1.0,
                "mic_muted": false, "brightness": -1.0,
            }),
            omitted: &["mounts", "osd"],
        },
        EventCase {
            event: Event::StatusUpdate {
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
                osd: Some(StatusOsd::Microphone),
            },
            expected: serde_json::json!({
                "type": "status.update", "cpu": 0.25, "memory": 0.5, "load": 1.0,
                "net_rx": 100.0, "net_tx": 50.0, "disk_free": 10.0,
                "disk_total": 20.0,
                "mounts": [{ "path": "/", "free": 10.0, "total": 20.0 }],
                "volume": 0.8, "muted": false, "mic_volume": 0.5,
                "mic_muted": true, "brightness": 0.75, "osd": "microphone",
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::AiUsage {
                usage: vec![AiUsage {
                    provider: "openai".into(),
                    primary: None,
                    secondary: None,
                    remaining: None,
                    primary_seconds: None,
                    secondary_seconds: None,
                    primary_reset: None,
                    secondary_reset: None,
                }],
            },
            expected: serde_json::json!({
                "type": "ai.usage", "usage": [{ "provider": "openai" }],
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::AiAuth {
                provider: "openai".into(),
                state: "complete".into(),
                url: None,
                code: None,
                message: None,
            },
            expected: serde_json::json!({
                "type": "ai.auth", "provider": "openai", "state": "complete",
            }),
            omitted: &["url", "code", "message"],
        },
        EventCase {
            event: Event::OutputLayout {
                outputs: vec![table_output_info()],
            },
            expected: serde_json::json!({
                "type": "output.layout",
                "outputs": [{
                    "name": "DP-1", "make": "", "model": "", "serial": "",
                    "enabled": true, "role": "desktop", "vrr": "off",
                    "vrr_effective": false, "active": false,
                    "x": 0, "y": 0, "width": 1920, "height": 1080,
                    "usable_x": 0, "usable_y": 0, "usable_width": 1920,
                    "usable_height": 1080, "hdr": false, "hdr_capable": false,
                    "scale": 1.0, "transform": "normal", "modes": [],
                }],
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ShellCommand {
                command: "output.focus".into(),
                args: vec!["right".into()],
            },
            expected: serde_json::json!({
                "type": "shell.command", "command": "output.focus",
                "args": ["right"],
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::GestureBegin {
                kind: GestureKind::Swipe,
                fingers: 3,
            },
            expected: serde_json::json!({
                "type": "gesture.begin", "kind": "swipe", "fingers": 3,
            }),
            omitted: &[],
        },
        // Pinch-only fields absent on a swipe update.
        EventCase {
            event: Event::GestureUpdate {
                kind: GestureKind::Swipe,
                dx: 1.5,
                dy: -2.5,
                scale: None,
                rotation: None,
            },
            expected: serde_json::json!({
                "type": "gesture.update", "kind": "swipe", "dx": 1.5, "dy": -2.5,
            }),
            omitted: &["scale", "rotation"],
        },
        EventCase {
            event: Event::GestureUpdate {
                kind: GestureKind::Pinch,
                dx: 0.0,
                dy: 0.0,
                scale: Some(1.25),
                rotation: Some(-0.5),
            },
            expected: serde_json::json!({
                "type": "gesture.update", "kind": "pinch", "dx": 0.0, "dy": 0.0,
                "scale": 1.25, "rotation": -0.5,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::GestureEnd {
                kind: GestureKind::Pinch,
                cancelled: false,
            },
            expected: serde_json::json!({
                "type": "gesture.end", "kind": "pinch", "cancelled": false,
            }),
            omitted: &[],
        },
        // Empty devices/purpose are omitted so an older shell sees the
        // message it has always seen.
        EventCase {
            event: Event::ScreencastPick {
                id: 1,
                sources: vec![CastSource {
                    kind: "output".into(),
                    label: "DP-1".into(),
                    detail: String::new(),
                }],
                selected: 0,
                devices: Vec::new(),
                purpose: String::new(),
            },
            expected: serde_json::json!({
                "type": "screencast.pick", "id": 1,
                "sources": [{ "kind": "output", "label": "DP-1", "detail": "" }],
                "selected": 0,
            }),
            omitted: &["devices", "purpose"],
        },
        EventCase {
            event: Event::ScreencastPick {
                id: 2,
                sources: Vec::new(),
                selected: 0,
                devices: vec!["keyboard".into(), "mouse".into()],
                purpose: "input-capture".into(),
            },
            expected: serde_json::json!({
                "type": "screencast.pick", "id": 2, "sources": [],
                "selected": 0, "devices": ["keyboard", "mouse"],
                "purpose": "input-capture",
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ScreencastPickDone { id: 1 },
            expected: serde_json::json!({ "type": "screencast.pick.done", "id": 1 }),
            omitted: &[],
        },
        EventCase {
            event: Event::ScreencastActive { active: true },
            expected: serde_json::json!({
                "type": "screencast.active", "active": true,
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ShortcutsPick {
                id: 1,
                app: String::new(),
                shortcuts: vec![ShortcutRow {
                    id: "ptt".into(),
                    description: "Push to talk".into(),
                    trigger: "Mod4+Shift+s".into(),
                }],
            },
            expected: serde_json::json!({
                "type": "shortcuts.pick", "id": 1, "app": "",
                "shortcuts": [{
                    "id": "ptt", "description": "Push to talk",
                    "trigger": "Mod4+Shift+s",
                }],
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ShortcutsPickDone { id: 1 },
            expected: serde_json::json!({ "type": "shortcuts.pick.done", "id": 1 }),
            omitted: &[],
        },
        EventCase {
            event: Event::ShellReload,
            expected: serde_json::json!({ "type": "shell.reload" }),
            omitted: &[],
        },
        EventCase {
            event: Event::ExtensionsList {
                extensions: vec![ShellExtension {
                    id: "ext1".into(),
                    name: "Ext One".into(),
                    slot: ExtensionSlot::BarLeft,
                    script: "file:///ext/index.js?v=1".into(),
                    style: None,
                    revision: "1".into(),
                    version: None,
                    description: None,
                    options: None,
                }],
            },
            expected: serde_json::json!({
                "type": "extensions.list",
                "extensions": [{
                    "id": "ext1", "name": "Ext One", "slot": "bar-left",
                    "script": "file:///ext/index.js?v=1", "revision": "1",
                }],
            }),
            omitted: &[],
        },
        EventCase {
            event: Event::ExtensionsChanged {
                extensions: Vec::new(),
                changed: Vec::new(),
                removed: Vec::new(),
            },
            expected: serde_json::json!({
                "type": "extensions.changed", "extensions": [],
            }),
            omitted: &["changed", "removed"],
        },
        EventCase {
            event: Event::Error {
                context: "ipc".into(),
                message: "unknown IPC message type 'x'".into(),
            },
            expected: serde_json::json!({
                "type": "error", "context": "ipc",
                "message": "unknown IPC message type 'x'",
            }),
            omitted: &[],
        },
    ]
}

#[test]
fn every_event_variant_round_trips_with_its_documented_wire_shape() {
    let table = event_table();

    // Completeness: the table must carry a row for every variant the enum
    // declares (via the same source introspection the docs test uses), so a
    // new variant cannot slip in unpinned. Rows may repeat a variant to pin
    // both the Some and None ends of an optional field.
    let declared: Vec<&str> = crate::schema::event_variants()
        .iter()
        .map(|v| v.wire_name)
        .collect();
    assert_eq!(
        declared.len(),
        48,
        "Event variant count drifted: {declared:?}"
    );
    let pinned: Vec<&str> = table
        .iter()
        .map(|c| c.expected["type"].as_str().expect("type member"))
        .collect();
    for name in &declared {
        assert!(pinned.contains(name), "{name} has no row in the table");
    }
    for name in &pinned {
        assert!(
            declared.contains(name),
            "table names undeclared type {name}"
        );
    }
    // docs/ipc.md's compositor→shell table is the documented name set
    // (excluding the screencast `kind` keys table that follows it).
    let doc = include_str!("../../../../docs/ipc.md");
    for name in &pinned {
        assert!(
            doc.contains(&format!("| `{name}` |")),
            "{name} is not documented"
        );
    }

    for case in &table {
        let name = case.expected["type"].as_str().unwrap();
        let value = json(&case.event);
        assert_eq!(value, case.expected, "{name}: serialised shape drifted");
        for key in case.omitted {
            assert!(
                value.get(key).is_none(),
                "{name}: {key} must be omitted, not sent as null/empty"
            );
        }
        let text = serde_json::to_string(&case.event).expect("serialize");
        assert!(!text.contains(":null"), "{name}: sent a JSON null: {text}");
        let decoded: Event = serde_json::from_str(&text).expect("round-trip");
        assert_eq!(decoded, case.event, "{name}: round-trip mismatch");
    }
}

/// Optional fields must accept both absence and an explicit JSON `null`
/// (old/hand-written senders), and defaulted fields must accept absence —
/// while a copy via the wire never invents `null` for them.
#[test]
fn omitted_and_null_optional_fields_deserialise_to_the_same_event() {
    let cases: Vec<(&str, Event)> = vec![
        (
            r#"{"type":"view.props","id":3,"title":"T","app_id":"a","content":"none"}"#,
            Event::ViewProps {
                id: 3,
                title: "T".into(),
                app_id: "a".into(),
                tag: None,
                icon: None,
                content: "none".into(),
            },
        ),
        (
            r#"{"type":"view.props","id":3,"title":"T","app_id":"a","tag":null,"icon":null,"content":"none"}"#,
            Event::ViewProps {
                id: 3,
                title: "T".into(),
                app_id: "a".into(),
                tag: None,
                icon: None,
                content: "none".into(),
            },
        ),
        // `content` absent reads as "none" (pre-content messages).
        (
            r#"{"type":"view.props","id":3,"title":"T","app_id":"a"}"#,
            Event::ViewProps {
                id: 3,
                title: "T".into(),
                app_id: "a".into(),
                tag: None,
                icon: None,
                content: "none".into(),
            },
        ),
        (
            r#"{"type":"view.parent","id":8}"#,
            Event::ViewParent {
                id: 8,
                parent: None,
            },
        ),
        (
            r#"{"type":"view.parent","id":8,"parent":null}"#,
            Event::ViewParent {
                id: 8,
                parent: None,
            },
        ),
        (
            r#"{"type":"mpris.update"}"#,
            Event::MprisUpdate { player: None },
        ),
        (
            r#"{"type":"mpris.update","player":null}"#,
            Event::MprisUpdate { player: None },
        ),
        (
            r#"{"type":"gesture.update","kind":"swipe","dx":1.0,"dy":2.0,"scale":null,"rotation":null}"#,
            Event::GestureUpdate {
                kind: GestureKind::Swipe,
                dx: 1.0,
                dy: 2.0,
                scale: None,
                rotation: None,
            },
        ),
        (
            r#"{"type":"workspace.request","action":"activate","id":"2","name":null,"output":null}"#,
            Event::WorkspaceRequest {
                action: "activate".into(),
                id: Some("2".into()),
                name: None,
                output: None,
            },
        ),
        (
            r#"{"type":"ai.auth","provider":"openai","state":"complete","url":null,"code":null,"message":null}"#,
            Event::AiAuth {
                provider: "openai".into(),
                state: "complete".into(),
                url: None,
                code: None,
                message: None,
            },
        ),
        // view.anr's defaulted strings: absent reads as "".
        (
            r#"{"type":"view.anr","id":7}"#,
            Event::ViewAnr {
                id: 7,
                app_id: String::new(),
                title: String::new(),
            },
        ),
        // StatusUpdate: absent mounts/osd and absent defaulted scalars.
        (
            r#"{"type":"status.update","cpu":-1.0,"memory":-1.0,"load":0.0,"net_rx":0.0,"net_tx":0.0,"disk_free":0.0,"disk_total":0.0}"#,
            Event::StatusUpdate {
                cpu: -1.0,
                memory: -1.0,
                load: 0.0,
                net_rx: 0.0,
                net_tx: 0.0,
                disk_free: 0.0,
                disk_total: 0.0,
                mounts: Vec::new(),
                volume: 0.0,
                muted: false,
                mic_volume: 0.0,
                mic_muted: false,
                brightness: 0.0,
                osd: None,
            },
        ),
        // ScreencastPick with no devices/purpose (the older shape).
        (
            r#"{"type":"screencast.pick","id":1,"sources":[],"selected":0}"#,
            Event::ScreencastPick {
                id: 1,
                sources: Vec::new(),
                selected: 0,
                devices: Vec::new(),
                purpose: String::new(),
            },
        ),
        // ExtensionsChanged with no changed/removed.
        (
            r#"{"type":"extensions.changed","extensions":[]}"#,
            Event::ExtensionsChanged {
                extensions: Vec::new(),
                changed: Vec::new(),
                removed: Vec::new(),
            },
        ),
        // ViewAdded without the fields added after it first shipped.
        (
            r#"{"type":"view.added","id":1,"title":"t","app_id":"a","output":"DP-1","min_width":0,"min_height":0,"replay":false,"floating":false,"width":10,"height":10}"#,
            Event::ViewAdded(ViewAdded {
                id: 1,
                title: "t".into(),
                app_id: "a".into(),
                tag: None,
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
                width: 10,
                height: 10,
                rect: None,
                pid: None,
            }),
        ),
    ];
    for (raw, expected) in &cases {
        let decoded: Event = serde_json::from_str(raw).expect("should deserialise");
        assert_eq!(&decoded, expected, "{raw}");
    }
}

/// The journal every process on the machine can read is not a place to put a
/// clipboard, a notification's text or a one-time OAuth code. `Event` is
/// printed whole at debug for everything posted to a shell
/// (`state/frame_clock.rs`), so the private payloads have to be redacted by
/// the `Debug` they go through.
#[test]
fn debug_redacts_what_is_private_over_the_wire() {
    let notification = Notification {
        id: 9,
        app_name: "Chat".into(),
        icon: String::new(),
        summary: "Alice".into(),
        body: "meet me at the pier".into(),
        urgency: 2,
        timeout: -1,
        actions: Vec::new(),
        at: 12,
    };
    let cases: Vec<(Event, &str)> = vec![
        (
            Event::ClipboardHistory {
                entries: vec![ClipboardEntry {
                    id: 4,
                    text: "correct horse battery staple".into(),
                }],
            },
            "correct horse battery staple",
        ),
        (
            Event::NotificationAdd(notification.clone()),
            "meet me at the pier",
        ),
        (
            Event::NotificationHistory {
                entries: vec![notification],
            },
            "meet me at the pier",
        ),
        (
            Event::SessionRestore {
                state: r#"{"views":[{"title":"secret"}]}"#.into(),
            },
            "views",
        ),
        (
            Event::AiAuth {
                provider: "openai".into(),
                state: "pending".into(),
                url: Some("https://example.invalid/device".into()),
                code: Some("WXYZ-1234".into()),
                message: None,
            },
            "WXYZ-1234",
        ),
        (
            Event::AiAuth {
                provider: "openai".into(),
                state: "error".into(),
                url: None,
                code: None,
                message: Some("device flow expired for alice@example.invalid".into()),
            },
            "alice@example.invalid",
        ),
        (
            Event::AiUsage {
                usage: vec![AiUsage {
                    provider: "openai".into(),
                    primary: Some(87.5),
                    secondary: Some(42.25),
                    remaining: Some(12.5),
                    primary_seconds: Some(3600),
                    secondary_seconds: Some(7200),
                    primary_reset: Some("resets-2031-01-01".into()),
                    secondary_reset: Some("resets-2032-02-02".into()),
                }],
            },
            "resets-2031-01-01",
        ),
    ];
    for (event, secret) in &cases {
        assert!(event.is_private(), "{event:?} should be private");
        let printed = format!("{event:?}");
        assert!(
            !printed.contains(secret),
            "Debug printed a private payload: {printed}"
        );
    }

    // A public event is printed with its fields intact — the redaction is for
    // the payloads `is_private` keeps off other clients, not for every string
    // an event carries.
    let focused = format!("{:?}", Event::ViewFocused { id: 7 });
    assert!(focused.contains('7'), "{focused}");

    // A login's progress is not a secret; the code and the address it is
    // redeemed at are.
    let auth = format!(
        "{:?}",
        Event::AiAuth {
            provider: "openai".into(),
            state: "pending".into(),
            url: Some("https://example.invalid/device".into()),
            code: Some("WXYZ-1234".into()),
            message: None,
        }
    );
    assert!(
        auth.contains("\"pending\"") && !auth.contains("example.invalid"),
        "{auth}"
    );

    // The same for a usage sample: the provider names the row and stays, the
    // plan figures and reset times it reported do not.
    let usage = format!(
        "{:?}",
        Event::AiUsage {
            usage: vec![AiUsage {
                provider: "openai".into(),
                primary: Some(87.5),
                secondary: None,
                remaining: Some(12.5),
                primary_seconds: Some(3600),
                secondary_seconds: None,
                primary_reset: Some("resets-2031-01-01".into()),
                secondary_reset: None,
            }],
        }
    );
    assert!(
        usage.contains("openai") && !usage.contains("87.5") && !usage.contains("resets-"),
        "{usage}"
    );
    assert!(usage.contains("<secret>"), "{usage}");
}

/// An entry logged on its own redacts its text too. `Event`'s `Debug` covers
/// the `clipboard.history` payload, but nothing stops a future debug site from
/// printing these — and the derived `Debug` printed every field.
#[test]
fn a_clipboard_entry_s_debug_redacts_its_text() {
    let entry = ClipboardEntry {
        id: 41,
        text: "correct horse battery staple".into(),
    };
    let printed = format!("{entry:?}");
    assert!(!printed.contains("correct horse"), "{printed}");
    assert!(
        printed.contains("<secret>") && printed.contains("41"),
        "{printed}"
    );
}

/// A notification logged on its own redacts its summary and body too.
/// `Event`'s `Debug` covers `notification.add` / `notification.history`, but
/// the derived `Debug` printed both verbatim at any other debug site.
#[test]
fn a_notifications_debug_redacts_its_summary_and_body() {
    let notification = Notification {
        id: 9,
        app_name: "Chat".into(),
        icon: String::new(),
        summary: "Alice".into(),
        body: "meet me at the pier".into(),
        urgency: 2,
        timeout: -1,
        actions: Vec::new(),
        at: 12,
    };
    let printed = format!("{notification:?}");
    assert!(!printed.contains("Alice"), "{printed}");
    assert!(!printed.contains("meet me at the pier"), "{printed}");
    assert!(
        printed.contains("<secret>") && printed.contains('9'),
        "{printed}"
    );
}

/// An AI usage row logged on its own redacts the usage values too. The
/// provider is the configured account's name, not the usage; the numbers
/// and reset times are what `is_private` keeps off the broadcast channel.
#[test]
fn an_ai_usage_s_debug_redacts_its_values() {
    let usage = AiUsage {
        provider: "openai".into(),
        primary: Some(87.5),
        secondary: Some(42.25),
        remaining: Some(12.5),
        primary_seconds: Some(3600),
        secondary_seconds: Some(7200),
        primary_reset: Some("resets-2031-01-01".into()),
        secondary_reset: Some("resets-2032-02-02".into()),
    };
    let printed = format!("{usage:?}");
    assert!(!printed.contains("87.5"), "{printed}");
    assert!(!printed.contains("resets-2031-01-01"), "{printed}");
    assert!(!printed.contains("resets-2032-02-02"), "{printed}");
    assert!(
        printed.contains("<secret>") && printed.contains("openai"),
        "{printed}"
    );
}
