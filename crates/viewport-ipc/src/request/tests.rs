// SPDX-License-Identifier: MIT

use super::*;

fn parse(json: &str) -> Request {
    serde_json::from_str(json).expect("should parse")
}

#[test]
fn a_view_id_outside_the_wire_type_is_refused() {
    // C truncated and this used to copy it, so 4294967297 addressed view
    // 1 and any two ids a multiple of 2^32 apart were the same window.
    // The wire type is a u32; an id outside it cannot name a view, and
    // wrapping it onto one is an alias, not a shorthand. This replaces
    // `a_negative_view_id_parses_the_way_c_cast_it`, which pinned the
    // truncation this refuses.
    assert!(serde_json::from_str::<Request>(r#"{"type":"view.focus","id":4294967297}"#).is_err());
    assert!(serde_json::from_str::<Request>(r#"{"type":"view.focus","id":-1}"#).is_err());
    // Every id field read through the same helper, the same refusal.
    assert!(serde_json::from_str::<Request>(r#"{"type":"view.close","id":-1}"#).is_err());
    assert!(serde_json::from_str::<Request>(
        r#"{"type":"view.layout","id":-1,"x":0,"y":0,"width":1,"height":1}"#
    )
    .is_err());
    // The extremes are real ids and keep working: 0 is NO_VIEW, and
    // u32::MAX is the "matches nothing" slot the C cast produced.
    assert_eq!(
        parse(r#"{"type":"view.focus","id":0}"#),
        Request::ViewFocus { id: 0 }
    );
    assert_eq!(
        parse(r#"{"type":"view.focus","id":4294967295}"#),
        Request::ViewFocus { id: u32::MAX }
    );
}

#[test]
fn absent_visible_means_visible() {
    assert_eq!(
        parse(r#"{"type":"view.visible","id":7}"#),
        Request::ViewVisible {
            id: 7,
            visible: true
        }
    );
}

#[test]
fn view_capture_requires_an_explicit_boolean() {
    assert_eq!(
        parse(r#"{"type":"view.capture","id":7,"capture":false}"#),
        Request::ViewCapture {
            id: 7,
            capture: false
        }
    );
    assert!(serde_json::from_str::<Request>(r#"{"type":"view.capture","id":7}"#).is_err());
    assert!(
        serde_json::from_str::<Request>(r#"{"type":"view.capture","id":7,"capture":"false"}"#)
            .is_err()
    );
}

#[test]
fn view_blur_requires_an_explicit_boolean() {
    // Like `view.capture` and `view.tearing`: a rule that asks for blur
    // must say so, so a malformed one cannot silently grant it.
    assert_eq!(
        parse(r#"{"type":"view.blur","id":7,"blur":true}"#),
        Request::ViewBlur { id: 7, blur: true }
    );
    assert!(serde_json::from_str::<Request>(r#"{"type":"view.blur","id":7}"#).is_err());
    assert!(
        serde_json::from_str::<Request>(r#"{"type":"view.blur","id":7,"blur":"true"}"#).is_err()
    );
}

#[test]
fn an_overlay_takes_the_pointer_unless_it_says_otherwise() {
    // Taking it is the default, and has to be: a notification drawn over a
    // window is visible, so a click on it belongs to the notification. The
    // shell asks for the other behaviour by name, and only for the bar
    // under 'auto' — see `passthrough`.
    assert_eq!(
        parse(
            r#"{"type":"shell.overlay","rects":[
                {"x":0,"y":0,"width":300,"height":120},
                {"x":0,"y":0,"width":1920,"height":30,"passthrough":true,"blur":true}]}"#
        ),
        Request::ShellOverlay {
            rects: vec![
                OverlayRect {
                    x: 0,
                    y: 0,
                    width: 300,
                    height: 120,
                    passthrough: false,
                    keep_focus: false,
                    blur: false,
                },
                OverlayRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 30,
                    passthrough: true,
                    keep_focus: false,
                    blur: true,
                },
            ],
        }
    );
}

#[test]
fn an_overlay_can_press_keys_without_taking_the_keyboard() {
    // The on-screen keyboard's rectangle — see `keep_focus`. Taking the
    // keyboard on a press stays the default and stays untouched here; this
    // is only the one overlay that asks out of it, and it asks by name.
    assert_eq!(
        parse(
            r#"{"type":"shell.overlay","rects":[
                {"x":1400,"y":900,"width":520,"height":180,"keep_focus":true}]}"#
        ),
        Request::ShellOverlay {
            rects: vec![OverlayRect {
                x: 1400,
                y: 900,
                width: 520,
                height: 180,
                passthrough: false,
                keep_focus: true,
                blur: false,
            }],
        }
    );
}

#[test]
fn absent_fullscreen_means_windowed() {
    assert_eq!(
        parse(r#"{"type":"view.fullscreen","id":7}"#),
        Request::ViewFullscreen {
            id: 7,
            fullscreen: false
        }
    );
}

#[test]
fn absent_maximized_means_restored() {
    assert_eq!(
        parse(r#"{"type":"view.maximized","id":7}"#),
        Request::ViewMaximized {
            id: 7,
            maximized: false
        }
    );
}

#[test]
fn absent_minimized_means_restored() {
    assert_eq!(
        parse(r#"{"type":"view.minimized","id":7}"#),
        Request::ViewMinimized {
            id: 7,
            minimized: false
        }
    );
}

#[test]
fn the_shells_workspace_list_parses_as_it_sends_it() {
    // Field for field what data/shell/outputs.js puts on the wire: a
    // workspace on screen, and one that is not. What is omitted matters as
    // much as what is there — the shell sends neither `active` nor
    // `urgent` for a workspace that is neither, and a default that came out
    // wrong would publish every workspace as active to every bar watching.
    let Request::WorkspaceList { workspaces } = parse(
        r#"{"type":"workspace.list","workspaces":[
             {"id":"1","name":"1","output":"DP-1","active":true},
             {"id":"4","name":"4","output":"DP-1","hidden":true}]}"#,
    ) else {
        panic!("should be a workspace list");
    };
    assert_eq!(
        workspaces,
        vec![
            Workspace {
                id: "1".into(),
                name: "1".into(),
                output: Some("DP-1".into()),
                active: true,
                urgent: false,
                hidden: false,
            },
            Workspace {
                id: "4".into(),
                name: "4".into(),
                output: Some("DP-1".into()),
                active: false,
                urgent: false,
                hidden: true,
            },
        ]
    );
}

#[test]
fn absent_hdr_enabled_is_a_toggle_not_a_disable() {
    assert_eq!(
        parse(r#"{"type":"output.hdr"}"#),
        Request::OutputHdr {
            name: None,
            enabled: None
        }
    );
}

#[test]
fn unit_variants_need_no_fields() {
    assert_eq!(parse(r#"{"type":"quit"}"#), Request::Quit);
    assert_eq!(
        parse(r#"{"type":"view.query"}"#),
        Request::ViewQuery { since: None }
    );
    assert_eq!(
        parse(r#"{"type":"output.confirm"}"#),
        Request::OutputConfirm
    );
}

/// `view.query` may carry a `since` snapshot sequence; absent means a full
/// snapshot, and a wrong-typed `since` refuses the whole message.
#[test]
fn view_query_since_is_optional_and_typed() {
    assert_eq!(
        parse(r#"{"type":"view.query"}"#),
        Request::ViewQuery { since: None }
    );
    assert_eq!(
        parse(r#"{"type":"view.query","since":7}"#),
        Request::ViewQuery { since: Some(7) }
    );
    assert_eq!(
        parse(r#"{"type":"view.query","since":null}"#),
        Request::ViewQuery { since: None }
    );
    assert!(serde_json::from_str::<Request>(r#"{"type":"view.query","since":"7"}"#).is_err());
    assert!(serde_json::from_str::<Request>(r#"{"type":"view.query","since":-1}"#).is_err());
}

#[test]
fn layout_geometry_is_flattened_not_nested() {
    let request = parse(r#"{"type":"view.layout","id":3,"x":10,"y":20,"width":800,"height":600}"#);
    let Request::ViewLayout(layout) = request else {
        panic!("wrong variant");
    };
    assert_eq!(layout.id, 3);
    assert_eq!(
        layout.resolve(Box::new(0, 0, 1, 1)).unwrap().box_,
        Box::new(10, 20, 800, 600)
    );
}

#[test]
fn absent_floating_means_tiled() {
    // A shell that says nothing about stacking gets the old behaviour,
    // which is the tiled one.
    let Request::ViewLayout(layout) =
        parse(r#"{"type":"view.layout","id":3,"x":0,"y":0,"width":8,"height":8}"#)
    else {
        panic!("wrong variant");
    };
    assert!(!layout.floating);

    let Request::ViewLayout(layout) =
        parse(r#"{"type":"view.layout","id":3,"x":0,"y":0,"width":8,"height":8,"floating":true}"#)
    else {
        panic!("wrong variant");
    };
    assert!(layout.floating);
}

#[test]
fn layout_keeps_current_geometry_for_absent_fields() {
    let Request::ViewLayout(layout) = parse(r#"{"type":"view.layout","id":3,"width":800}"#) else {
        panic!("wrong variant");
    };
    let resolved = layout.resolve(Box::new(10, 20, 300, 400)).unwrap();
    assert_eq!(resolved.box_, Box::new(10, 20, 800, 400));
    assert_eq!(resolved.scale, 1.0);
    assert_eq!(resolved.clip, None);
}

#[test]
fn degenerate_layout_is_dropped() {
    let Request::ViewLayout(layout) = parse(r#"{"type":"view.layout","id":3,"width":0}"#) else {
        panic!("wrong variant");
    };
    assert!(layout.resolve(Box::new(0, 0, 100, 100)).is_none());
}

#[test]
fn out_of_range_scale_falls_back_to_one() {
    for raw in ["0", "-0.5", "1.5"] {
        let Request::ViewLayout(layout) =
            parse(&format!(r#"{{"type":"view.layout","id":3,"scale":{raw}}}"#))
        else {
            panic!("wrong variant");
        };
        assert_eq!(layout.resolve(Box::new(0, 0, 10, 10)).unwrap().scale, 1.0);
    }
}

#[test]
fn clip_falls_back_to_the_new_layout_box() {
    let Request::ViewLayout(layout) = parse(
        r#"{"type":"view.layout","id":3,"x":5,"y":5,"width":100,"height":100,"clip":{"height":40}}"#,
    ) else {
        panic!("wrong variant");
    };
    let resolved = layout.resolve(Box::new(0, 0, 1, 1)).unwrap();
    assert_eq!(resolved.clip, Some(Box::new(5, 5, 100, 40)));
}

#[test]
fn output_configure_nests_mode() {
    let Request::OutputConfigure(config) = parse(
        r#"{"type":"output.configure","name":"DP-1","mode":{"width":2560,"height":1440,"refresh":143998},"scale":1.25,"transform":"flipped-90"}"#,
    ) else {
        panic!("wrong variant");
    };
    assert_eq!(config.name, "DP-1");
    assert_eq!(
        config.mode,
        Some(ModeRequest {
            width: 2560,
            height: 1440,
            refresh: 143998
        })
    );
    assert_eq!(config.scale, Some(1.25));
    assert_eq!(config.transform, Some(Transform::Flipped90));
    assert_eq!(config.enabled, None);
    assert_eq!(config.vrr, None);
    assert_eq!(config.mirror, None);
    assert_eq!(config.x, None);
}

#[test]
fn output_configure_parses_mirror_and_vrr_mode() {
    let Request::OutputConfigure(config) = parse(
        r#"{"type":"output.configure","name":"HDMI-A-1","mirror":"DP-1","vrr":"game-or-video"}"#,
    ) else {
        panic!("wrong variant");
    };
    assert_eq!(config.mirror.as_deref(), Some("DP-1"));
    assert_eq!(config.vrr, Some(crate::event::VrrMode::GameOrVideo));
}

#[test]
fn a_workspace_list_over_the_cap_is_a_parse_error() {
    // The shell sends a dozen at most; the cap exists for senders that are
    // broken or hostile, and the answer is the one any bad body gets.
    let list = format!(
        r#"{{"type":"workspace.list","workspaces":[{}]}}"#,
        (0..MAX_WORKSPACES + 1)
            .map(|n| format!(r#"{{"id":"{n}"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    let error = crate::parse(list.as_bytes()).unwrap_err();
    let crate::ParseError::BadBody { name, message } = error else {
        panic!("should be a bad body, not {error:?}");
    };
    assert_eq!(name, "workspace.list");
    assert!(message.contains("512"), "{message}");

    // At the cap, not over it, parses — the bound is inclusive.
    let at_cap = format!(
        r#"{{"type":"workspace.list","workspaces":[{}]}}"#,
        (0..MAX_WORKSPACES)
            .map(|n| format!(r#"{{"id":"{n}"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    let Request::WorkspaceList { workspaces } = parse(at_cap.as_str()) else {
        panic!("a list at the cap should parse");
    };
    assert_eq!(workspaces.len(), MAX_WORKSPACES);
}

#[test]
fn a_shell_overlay_over_the_cap_is_a_parse_error() {
    // Same bound as the compositor's own MAX_SHELL_OVERLAYS, at the parse
    // boundary rather than the storage one.
    let over = format!(
        r#"{{"type":"shell.overlay","rects":[{}]}}"#,
        (0..MAX_OVERLAY_RECTS + 1)
            .map(|n| format!(r#"{{"x":0,"y":0,"width":1,"height":1,"id":{n}}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    let error = crate::parse(over.as_bytes()).unwrap_err();
    let crate::ParseError::BadBody { name, message } = error else {
        panic!("should be a bad body, not {error:?}");
    };
    assert_eq!(name, "shell.overlay");
    assert!(message.contains("4096"), "{message}");

    // An absent list is still an empty overlay: the whole-list replace
    // semantics did not change with the bound.
    let Request::ShellOverlay { rects } = parse(r#"{"type":"shell.overlay"}"#) else {
        panic!("a bare shell.overlay should parse");
    };
    assert!(rects.is_empty());
}

#[test]
fn every_dispatch_table_entry_parses() {
    // The full table from src/ipc.c:1415, so a renamed variant fails here
    // rather than silently going unhandled at runtime.
    let table = [
        r#"{"type":"view.layout","id":1}"#,
        r#"{"type":"view.visible","id":1}"#,
        r#"{"type":"view.fullscreen","id":1}"#,
        r#"{"type":"view.focus","id":1}"#,
        r#"{"type":"view.close","id":1}"#,
        r#"{"type":"view.opacity","id":1}"#,
        r#"{"type":"view.query"}"#,
        r#"{"type":"shell.focus"}"#,
        r#"{"type":"shell.overview","active":true}"#,
        r#"{"type":"session.save","state":"{}"}"#,
        r#"{"type":"session.query"}"#,
        r#"{"type":"notification.action","id":1,"action":"open"}"#,
        r#"{"type":"notification.dismiss","id":1}"#,
        r#"{"type":"notification.expire","id":1}"#,
        r#"{"type":"output.configure","name":"DP-1"}"#,
        r#"{"type":"output.hdr","name":"DP-1","enabled":true}"#,
        r#"{"type":"output.confirm"}"#,
        r#"{"type":"output.active","name":"DP-1"}"#,
        r#"{"type":"output.query"}"#,
        r#"{"type":"output.test_add"}"#,
        r#"{"type":"output.test_remove"}"#,
        r#"{"type":"bind.add","chord":"Mod4+a","action":"focus.parent"}"#,
        r#"{"type":"quit"}"#,
    ];
    assert_eq!(table.len(), 23, "the C dispatch table has 23 rows");
    for json in table {
        serde_json::from_str::<Request>(json).unwrap_or_else(|e| panic!("{json}: {e}"));
    }
}

#[test]
fn rule_opacity_defaults_to_an_identity_multiplier() {
    let Request::ViewOpacityRule { id, opacity } = parse(r#"{"type":"view.opacity_rule","id":7}"#)
    else {
        panic!("view.opacity_rule should parse");
    };
    assert_eq!(id, 7);
    assert_eq!(opacity, 1.0);
}

/// The power picker's verbs, one word apart: each named action parses to
/// itself, so a rename fails here rather than as a row that does nothing
/// at runtime. Quit is not one of them — it is its own message, the reason
/// the variant's comment says so.
#[test]
fn a_power_action_is_a_named_verb() {
    for action in ["suspend", "reboot", "poweroff"] {
        assert_eq!(
            parse(&format!(r#"{{"type":"power.action","action":"{action}"}}"#)),
            Request::PowerAction {
                action: action.to_owned()
            }
        );
    }
}

/// One tap of the on-screen keyboard's Backspace key, as two messages —
/// which is the whole of what `osk.key` is: a keysym and whether it went
/// down or came back up, with nothing else to say about it.
#[test]
fn an_osk_key_is_a_keysym_and_whether_it_is_down() {
    assert_eq!(
        parse(r#"{"type":"osk.key","keysym":65288,"pressed":true}"#),
        Request::OskKey {
            keysym: 0xff08,
            pressed: true,
        }
    );
    assert_eq!(
        parse(r#"{"type":"osk.key","keysym":65288,"pressed":false}"#),
        Request::OskKey {
            keysym: 0xff08,
            pressed: false,
        }
    );
}

/// One wheel turn: notches on either axis, each defaulting to none, so a
/// message can name only the axis it actually means.
#[test]
fn an_input_scroll_is_notches_on_either_axis() {
    assert_eq!(
        parse(r#"{"type":"input.scroll","dy":3}"#),
        Request::InputScroll { dx: 0, dy: 3 }
    );
    assert_eq!(
        parse(r#"{"type":"input.scroll","dx":-1,"dy":2}"#),
        Request::InputScroll { dx: -1, dy: 2 }
    );
    // Neither axis is a wheel that did not turn, not a malformed one.
    assert_eq!(
        parse(r#"{"type":"input.scroll"}"#),
        Request::InputScroll { dx: 0, dy: 0 }
    );
}

/// A wheel count past what a hand could turn is clamped to
/// [`MAX_WHEEL_NOTCHES`], not refused and not passed through whole.
///
/// `i32::MAX` notches is `3.2e10` units of axis distance and a v120 that
/// saturates on the way to the client; the clamp keeps the direction the
/// sender meant at the largest magnitude a wheel could plausibly report.
/// A JSON number wider than `i32` lands in the same place rather than
/// failing the parse.
#[test]
fn a_wheel_count_past_a_hand_is_clamped_not_passed_through() {
    assert_eq!(MAX_WHEEL_NOTCHES, 255);
    assert_eq!(
        parse(r#"{"type":"input.scroll","dx":256,"dy":-100000}"#),
        Request::InputScroll {
            dx: MAX_WHEEL_NOTCHES,
            dy: -MAX_WHEEL_NOTCHES
        }
    );
    assert_eq!(
        parse(r#"{"type":"input.scroll","dy":2147483647}"#),
        Request::InputScroll {
            dx: 0,
            dy: MAX_WHEEL_NOTCHES
        }
    );
    assert_eq!(
        parse(r#"{"type":"input.scroll","dy":-2147483648}"#),
        Request::InputScroll {
            dx: 0,
            dy: -MAX_WHEEL_NOTCHES
        }
    );
    // Wider than the wire type, and the bound is still the answer.
    assert_eq!(
        parse(r#"{"type":"input.scroll","dy":9999999999}"#),
        Request::InputScroll {
            dx: 0,
            dy: MAX_WHEEL_NOTCHES
        }
    );
    // Inside the bound, a count is the count it arrived as.
    assert_eq!(
        parse(r#"{"type":"input.scroll","dx":-255,"dy":255}"#),
        Request::InputScroll { dx: -255, dy: 255 }
    );
    // The tray wheel shares the bound: a volume applet is told a step a
    // hand could turn, not `i32::MAX` of them.
    let Request::TrayScroll { delta, .. } =
        parse(r#"{"type":"tray.scroll","id":"a/b","delta":2147483647}"#)
    else {
        panic!("not a tray.scroll message");
    };
    assert_eq!(delta, MAX_WHEEL_NOTCHES);
    let Request::TrayScroll { delta, .. } =
        parse(r#"{"type":"tray.scroll","id":"a/b","delta":-2147483648}"#)
    else {
        panic!("not a tray.scroll message");
    };
    assert_eq!(delta, -MAX_WHEEL_NOTCHES);
}

/// The two radios, whose messages are the only ones that carry a secret
/// and the only ones that name a device by a hardware address.
///
/// A passphrase is optional because a known network does not need one, and
/// the toggles' `enabled` is optional because absent means toggle — the
/// shape `output.hdr` already uses. Both defaults are what a shell relies
/// on rather than a convenience: a picker that had to say "toggle" would
/// have to know what the state was first, which is a race with the
/// snapshot it drew from.
#[test]
fn the_radios_take_a_secret_and_toggle_without_one() {
    assert_eq!(
        parse(r#"{"type":"network.connect","ssid":"kitchen"}"#),
        Request::NetworkConnect {
            ssid: "kitchen".to_owned(),
            passphrase: None,
        }
    );
    assert_eq!(
        parse(r#"{"type":"network.connect","ssid":"kitchen","passphrase":"hunter2"}"#),
        Request::NetworkConnect {
            ssid: "kitchen".to_owned(),
            passphrase: Some("hunter2".to_owned()),
        }
    );
    assert_eq!(
        parse(r#"{"type":"network.radio"}"#),
        Request::NetworkRadio { enabled: None }
    );
    assert_eq!(
        parse(r#"{"type":"bluetooth.scan","enabled":false}"#),
        Request::BluetoothScan {
            enabled: Some(false)
        }
    );
    assert_eq!(
        parse(r#"{"type":"bluetooth.device","address":"AA:BB:CC:DD:EE:FF","action":"connect"}"#),
        Request::BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_owned(),
            action: "connect".to_owned(),
        }
    );
}

/// A tray click names an item, a button and where the pointer was, and a
/// scroll names how far it turned. Both default rather than fail on the
/// fields a terse shell leaves out.
#[test]
fn tray_messages_carry_the_item_and_the_pointer() {
    let Request::TrayActivate {
        id, button, x, y, ..
    } = parse(
        r#"{"type":"tray.activate","id":":1.42/StatusNotifierItem","button":"secondary","x":40,"y":8}"#,
    )
    else {
        panic!("not a tray.activate message");
    };
    assert_eq!(
        (id.as_str(), button.as_str(), x, y),
        (":1.42/StatusNotifierItem", "secondary", 40, 8)
    );

    // Everything but the item omitted: a primary click at the origin.
    let Request::TrayActivate { button, x, y, .. } =
        parse(r#"{"type":"tray.activate","id":"a/b"}"#)
    else {
        panic!("not a tray.activate message");
    };
    assert_eq!((button.as_str(), x, y), ("", 0, 0));

    let Request::TrayScroll {
        delta, orientation, ..
    } = parse(r#"{"type":"tray.scroll","id":"a/b","delta":-1}"#)
    else {
        panic!("not a tray.scroll message");
    };
    assert_eq!((delta, orientation.as_str()), (-1, ""));
}

#[test]
fn status_volume_names_a_node_and_what_to_do_to_it() {
    let Request::StatusVolume {
        target,
        delta,
        mute,
    } = parse(r#"{"type":"status.volume","target":"sink","delta":5}"#)
    else {
        panic!("not a status.volume message");
    };
    assert_eq!(target, "sink");
    assert_eq!(delta, Some(5));
    assert!(!mute, "a volume change is not a mute");

    // Down, and the microphone rather than the speakers.
    let Request::StatusVolume { target, delta, .. } =
        parse(r#"{"type":"status.volume","target":"source","delta":-5}"#)
    else {
        panic!("not a status.volume message");
    };
    assert_eq!((target.as_str(), delta), ("source", Some(-5)));

    // Mute alone, which names no delta at all.
    let Request::StatusVolume { delta, mute, .. } =
        parse(r#"{"type":"status.volume","target":"sink","mute":true}"#)
    else {
        panic!("not a status.volume message");
    };
    assert_eq!(delta, None);
    assert!(mute);
}

#[test]
fn ai_login_names_the_provider() {
    let Request::AiLogin { provider } = parse(r#"{"type":"ai.login","provider":"openai"}"#) else {
        panic!("not an ai.login message");
    };
    assert_eq!(provider, "openai");
}

#[test]
fn status_refresh_is_a_unit_request() {
    // Not in the C-parity table: this request has no counterpart in the C
    // build, and adding a row would make that table's count assertion mean
    // something else.
    assert!(matches!(
        parse(r#"{"type":"status.refresh"}"#),
        Request::StatusRefresh
    ));
}

#[test]
fn a_shell_command_carries_its_arguments_and_needs_none() {
    // Deliberately not in the table above. That one is parity with the C
    // build's dispatch, and this request has no counterpart there — adding
    // a row would make its count assertion mean something else.
    let Request::ShellCommand { command, args } =
        parse(r#"{"type":"shell.command","command":"output.focus","args":["right"]}"#)
    else {
        panic!("not a shell command");
    };
    assert_eq!(command, "output.focus");
    assert_eq!(args, ["right"]);

    // Most verbs take none, and writing `"args": []` for every one of them
    // is the sort of thing a caller gets wrong once and then debugs.
    let Request::ShellCommand { command, args } =
        parse(r#"{"type":"shell.command","command":"layout.overview"}"#)
    else {
        panic!("not a shell command");
    };
    assert_eq!(command, "layout.overview");
    assert!(args.is_empty());
}

#[test]
fn gesture_capture_is_a_whole_typed_declaration() {
    let Request::GestureCapture { gestures } = parse(
        r#"{"type":"gesture.capture","gestures":[{"kind":"swipe","fingers":3},{"kind":"pinch","fingers":2}]}"#,
    ) else {
        panic!("not a gesture.capture message");
    };
    assert_eq!(
        gestures,
        vec![
            GestureCaptureSpec {
                kind: GestureKind::Swipe,
                fingers: 3,
            },
            GestureCaptureSpec {
                kind: GestureKind::Pinch,
                fingers: 2,
            },
        ]
    );
    assert!(matches!(
        parse(r#"{"type":"gesture.capture"}"#),
        Request::GestureCapture { gestures } if gestures.is_empty()
    ));
}

#[test]
fn shell_exec_carries_the_command_line() {
    // Not in the C-parity table above: this request has no counterpart in
    // the C build, and adding a row would make that table's count
    // assertion mean something else.
    let Request::ShellExec { command } =
        parse(r#"{"type":"shell.exec","command":"wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+"}"#)
    else {
        panic!("not a shell.exec message");
    };
    assert_eq!(command, "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+");
}

#[test]
fn config_gaps_carries_the_inner_value() {
    // Not in the C-parity table above: this request has no counterpart in
    // the C build, and adding a row would make that table's count
    // assertion mean something else.
    let Request::ConfigGaps {
        inner,
        outer,
        smart,
    } = parse(r#"{"type":"config.gaps","inner":15,"outer":4,"smart":true}"#)
    else {
        panic!("not a config.gaps message");
    };
    assert_eq!(inner, Some(15));
    assert_eq!(outer, Some(4));
    assert_eq!(smart, Some(true));

    // A gap of zero is a deliberate request (no spacing at all).
    let Request::ConfigGaps { inner, .. } = parse(r#"{"type":"config.gaps","inner":0}"#) else {
        panic!("not a config.gaps message");
    };
    assert_eq!(inner, Some(0));

    // Every field is optional, so a bare message changes nothing.
    let Request::ConfigGaps {
        inner,
        outer,
        smart,
    } = parse(r#"{"type":"config.gaps"}"#)
    else {
        panic!("not a config.gaps message");
    };
    assert_eq!(inner, None);
    assert_eq!(outer, None);
    assert_eq!(smart, None);
}

#[test]
fn config_border_carries_the_radius() {
    let Request::ConfigBorder {
        radius,
        width,
        smart,
        animated,
    } = parse(r#"{"type":"config.border","radius":12,"width":3,"smart":true,"animated":true}"#)
    else {
        panic!("not a config.border message");
    };
    assert_eq!(radius, Some(12));
    assert_eq!(width, Some(3));
    assert_eq!(smart, Some(true));
    assert_eq!(animated, Some(true));

    // Square corners and no border at all, both asked for on purpose.
    let Request::ConfigBorder { radius, width, .. } =
        parse(r#"{"type":"config.border","radius":0,"width":0}"#)
    else {
        panic!("not a config.border message");
    };
    assert_eq!((radius, width), (Some(0), Some(0)));

    // Absent is not false: an absent `smart` in the config follows
    // `gaps.smart`, and a message that omits it changes nothing.
    let Request::ConfigBorder {
        radius,
        width,
        smart,
        animated,
    } = parse(r#"{"type":"config.border"}"#)
    else {
        panic!("not a config.border message");
    };
    assert_eq!((radius, width, smart, animated), (None, None, None, None));
}

#[test]
fn config_wallpaper_carries_the_picture_and_the_fitting() {
    let Request::ConfigWallpaper { path, mode } =
        parse(r#"{"type":"config.wallpaper","path":"/pic/wall.png","mode":"tile"}"#)
    else {
        panic!("not a config.wallpaper message");
    };
    assert_eq!(path.as_deref(), Some("/pic/wall.png"));
    assert_eq!(mode.as_deref(), Some("tile"));

    // Either half alone: the mode is switched while trying a picture out,
    // and swapping the picture keeps the mode.
    let Request::ConfigWallpaper { path, mode } =
        parse(r#"{"type":"config.wallpaper","mode":"center"}"#)
    else {
        panic!("not a config.wallpaper message");
    };
    assert_eq!((path, mode.as_deref()), (None, Some("center")));

    // And the empty string, which is the only way back to the shell's own
    // background — distinct from an absent `path`, which changes nothing.
    let Request::ConfigWallpaper { path, .. } = parse(r#"{"type":"config.wallpaper","path":""}"#)
    else {
        panic!("not a config.wallpaper message");
    };
    assert_eq!(path.as_deref(), Some(""));
}

#[test]
fn config_wallpaper_options_carries_the_object_through() {
    let Request::ConfigWallpaperOptions { options } =
        parse(r#"{"type":"config.wallpaper_options","options":{"duration":30}}"#)
    else {
        panic!("not a config.wallpaper_options message");
    };
    assert_eq!(options.expect("options")["duration"], 30);

    // Absent options clears them, distinct from an empty object.
    let Request::ConfigWallpaperOptions { options } =
        parse(r#"{"type":"config.wallpaper_options"}"#)
    else {
        panic!("not a config.wallpaper_options message");
    };
    assert_eq!(options, None);
}

#[test]
fn config_cursor_carries_the_hide_trio() {
    let Request::ConfigCursor {
        hide_after_ms,
        hide_on_key_press,
        hide_on_touch,
        theme,
        size,
        follow_mouse,
        follow_mouse_threshold,
        follow_mouse_shrink,
        no_warps,
        warp_on_change_workspace,
    } = parse(
        r#"{"type":"config.cursor","hide_after_ms":0,"hide_on_key_press":true,"theme":"Adwaita","size":24,"follow_mouse":true,"follow_mouse_threshold":1.5,"follow_mouse_shrink":4,"no_warps":true,"warp_on_change_workspace":2}"#,
    )
    else {
        panic!("not a config.cursor message");
    };
    assert_eq!(hide_after_ms, Some(0));
    assert_eq!(hide_on_key_press, Some(true));
    assert_eq!(hide_on_touch, None);
    assert_eq!(theme.as_deref(), Some("Adwaita"));
    assert_eq!(size, Some(24));
    assert_eq!(follow_mouse, Some(true));
    assert_eq!(follow_mouse_threshold, Some(1.5));
    assert_eq!(follow_mouse_shrink, Some(4.0));
    assert_eq!(no_warps, Some(true));
    assert_eq!(warp_on_change_workspace, Some(2));

    // The shrink is optional like the rest: absent leaves it out of the
    // message rather than answering a default the sender never named.
    let Request::ConfigCursor {
        follow_mouse_shrink,
        ..
    } = parse(r#"{"type":"config.cursor","follow_mouse":true}"#)
    else {
        panic!("not a config.cursor message");
    };
    assert_eq!(follow_mouse_shrink, None);

    // Zero is off, not immediate — the value a verification tool sends
    // when it needs the cursor drawn in every capture.
    let Request::ConfigCursor { hide_after_ms, .. } =
        parse(r#"{"type":"config.cursor","hide_after_ms":2000}"#)
    else {
        panic!("not a config.cursor message");
    };
    assert_eq!(hide_after_ms, Some(2000));

    // Bare is the toggle: every field absent, the compositor flips the
    // deadline between never and the 2000ms default.
    let Request::ConfigCursor {
        theme,
        size,
        follow_mouse,
        follow_mouse_threshold,
        ..
    } = parse(r#"{"type":"config.cursor"}"#)
    else {
        panic!("not a config.cursor message");
    };
    assert_eq!(
        (theme, size, follow_mouse, follow_mouse_threshold),
        (None, None, None, None)
    );
}

/// The shell-carried setters carry their fields the way `config.gaps`
/// does: present fields set, absent ones leave what was standing.
#[test]
fn config_shell_setters_carry_their_fields() {
    let Request::ConfigMotion {
        enabled,
        duration,
        slow,
        ease,
    } = parse(r#"{"type":"config.motion","enabled":false,"duration":120.0,"ease":"linear"}"#)
    else {
        panic!("not a config.motion message");
    };
    assert_eq!(
        (enabled, duration, slow, ease.as_deref()),
        (Some(false), Some(120.0), None, Some("linear"))
    );

    // The bar widgets ride as JSON, in the file's tagged shape.
    let Request::ConfigBarWidgets { widgets } = parse(
        r#"{"type":"config.bar_widgets","widgets":[{"type":"disk","path":"/home"},{"type":"volume"}]}"#,
    ) else {
        panic!("not a config.bar_widgets message");
    };
    let widgets = widgets.expect("the widgets were given");
    assert_eq!(widgets[0]["type"], "disk");
    assert_eq!(widgets[1]["type"], "volume");

    // The whole-item override, bare strings and widgets alike.
    let Request::ConfigBarItems { items } =
        parse(r#"{"type":"config.bar_items","items":["clock",{"type":"net"}]}"#)
    else {
        panic!("not a config.bar_items message");
    };
    let items = items.expect("the items were given");
    assert_eq!(items[0], "clock");

    // An empty workspaces object is the clear, not nothing.
    let Request::ConfigWorkspaces { rules } = parse(r#"{"type":"config.workspaces","rules":{}}"#)
    else {
        panic!("not a config.workspaces message");
    };
    assert_eq!(rules, Some(serde_json::json!({})));

    // The layout registry takes the resolved list form.
    let Request::ConfigLayoutExtensions { extensions } = parse(
        r#"{"type":"config.layout_extensions","extensions":[{"name":"mine","url":"file:///mine.js"}]}"#,
    ) else {
        panic!("not a config.layout_extensions message");
    };
    let extensions = extensions.expect("the extensions were given");
    assert_eq!(extensions[0].name, "mine");
    assert_eq!(extensions[0].url, "file:///mine.js");

    // Absent leaves the registry alone; an empty list is the clear. An
    // explicit null is neither — it is a malformed message, refused the
    // way `notification.forget`'s null id is, rather than read as absent.
    assert_eq!(
        parse(r#"{"type":"config.layout_extensions"}"#),
        Request::ConfigLayoutExtensions { extensions: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.layout_extensions","extensions":[]}"#),
        Request::ConfigLayoutExtensions {
            extensions: Some(vec![])
        }
    );
    assert!(serde_json::from_str::<Request>(
        r#"{"type":"config.layout_extensions","extensions":null}"#
    )
    .is_err());
}

/// An explicit `null` on a bounded optional config list is refused rather
/// than read as absent — the `id_not_null` precedent on the forget and
/// reload messages. Absent keeps the current value (handled by
/// `#[serde(default)]`, never reaching the list deserializer), an empty
/// list is the deliberate clear, and `null` is a malformed message the
/// sender hears about as a parse error instead of a silent no-op.
#[test]
fn explicit_null_on_a_bounded_opt_config_list_is_refused() {
    for raw in [
        r#"{"type":"config.layout_extensions","extensions":null}"#,
        r#"{"type":"config.extensions","enable":null}"#,
        r#"{"type":"config.extensions","disable":null}"#,
        r#"{"type":"config.extensions","enable":null,"disable":["a"]}"#,
    ] {
        let err = serde_json::from_str::<Request>(raw).expect_err(raw);
        assert!(
            err.to_string().contains("explicit null is not absent"),
            "{raw}: {err}"
        );
    }

    // Absent still means absent, and the empty list still clears.
    assert_eq!(
        parse(r#"{"type":"config.extensions"}"#),
        Request::ConfigExtensions {
            enabled: None,
            hot_reload: None,
            enable: None,
            disable: None,
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.extensions","enable":[],"disable":[]}"#),
        Request::ConfigExtensions {
            enabled: None,
            hot_reload: None,
            enable: Some(vec![]),
            disable: Some(vec![]),
        }
    );
}

/// Absent toggles and present sets, which is the difference between a
/// keybinding and a switch drawn on a panel — the same split `output.hdr`
/// makes, for the same reason.
#[test]
fn dark_mode_toggles_when_nobody_said_which_way() {
    assert_eq!(
        parse(r#"{"type":"config.dark_mode"}"#),
        Request::ConfigDarkMode { enabled: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.dark_mode","enabled":false}"#),
        Request::ConfigDarkMode {
            enabled: Some(false)
        }
    );
}

#[test]
fn game_mode_toggles_when_nobody_said_which_way() {
    assert_eq!(
        parse(r#"{"type":"config.game_mode"}"#),
        Request::ConfigGameMode { enabled: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.game_mode","enabled":true}"#),
        Request::ConfigGameMode {
            enabled: Some(true)
        }
    );
}

/// The two verbless messages the settings panel needs: one that writes the
/// runtime settings down and one that puts the monitors back. Both carry
/// nothing, so the whole of what there is to check is that the name
/// reaches the variant.
#[test]
fn saving_and_reverting_are_bodyless() {
    assert_eq!(parse(r#"{"type":"config.save"}"#), Request::ConfigSave);
    assert_eq!(parse(r#"{"type":"output.revert"}"#), Request::OutputRevert);
}

/// The setters with new machinery behind them carry their fields the way
/// `config.gaps` does: every field optional, only the ones given changed.
/// `config.input` is the one that has to name a device.
#[test]
fn config_setters_with_machinery_carry_their_fields() {
    let Request::ConfigIdle {
        lock_after,
        blank_after,
        lock_delay,
        lock_command,
        dim_after,
        dim_floor,
    } = parse(
        r#"{"type":"config.idle","lock_after":600,"lock_delay":10,"lock_command":"swaylock","dim_after":300,"dim_floor":0.1}"#,
    )
    else {
        panic!("not a config.idle message");
    };
    assert_eq!(lock_after, Some(600));
    assert_eq!(blank_after, None);
    assert_eq!(lock_delay, Some(10));
    assert_eq!(lock_command.as_deref(), Some("swaylock"));
    assert_eq!(dim_after, Some(300));
    assert_eq!(dim_floor, Some(0.1));

    let Request::ConfigLid { action } = parse(r#"{"type":"config.lid","action":"lock"}"#) else {
        panic!("not a config.lid message");
    };
    assert_eq!(action.as_deref(), Some("lock"));

    let Request::ConfigKeyboard {
        layout,
        variant,
        options,
        rules,
        model,
        repeat_rate,
        repeat_delay,
    } = parse(
        r#"{"type":"config.keyboard","layout":"de","variant":"neo","options":"caps:escape","rules":"evdev","model":"pc105","repeat_rate":30,"repeat_delay":250}"#,
    )
    else {
        panic!("not a config.keyboard message");
    };
    assert_eq!(layout.as_deref(), Some("de"));
    assert_eq!(variant.as_deref(), Some("neo"));
    assert_eq!(options.as_deref(), Some("caps:escape"));
    assert_eq!(rules.as_deref(), Some("evdev"));
    assert_eq!(model.as_deref(), Some("pc105"));
    assert_eq!(repeat_rate, Some(30));
    assert_eq!(repeat_delay, Some(250));

    let Request::ConfigInput {
        device,
        tap,
        accel_speed,
        accel_profile,
        scroll_factor,
        scroll_button,
        scroll_button_lock,
        drag_3fg,
        ..
    } = parse(
        r#"{"type":"config.input","device":"046d:c52b:USB Receiver","tap":true,"accel_speed":0.5,"accel_profile":"adaptive","scroll_factor":1.5,"scroll_button":274,"scroll_button_lock":true,"drag_3fg":false}"#,
    )
    else {
        panic!("not a config.input message");
    };
    assert_eq!(device.as_deref(), Some("046d:c52b:USB Receiver"));
    assert_eq!(tap, Some(true));
    assert_eq!(accel_speed, Some(0.5));
    assert_eq!(accel_profile.as_deref(), Some("adaptive"));
    assert_eq!(scroll_factor, Some(1.5));
    assert_eq!(scroll_button, Some(274));
    assert_eq!(scroll_button_lock, Some(true));
    assert_eq!(drag_3fg, Some(false));

    let Request::ConfigNotifications {
        sound_file,
        sound_name,
        history,
        dnd,
    } = parse(
        r#"{"type":"config.notifications","sound_file":"/sounds/notify.ogg","history":20,"dnd":true}"#,
    )
    else {
        panic!("not a config.notifications message");
    };
    assert_eq!(sound_file.as_deref(), Some("/sounds/notify.ogg"));
    assert_eq!(sound_name, None);
    assert_eq!(history, Some(20));
    assert_eq!(dnd, Some(true));

    let Request::ConfigMagnify { step, max } =
        parse(r#"{"type":"config.magnify","step":0.25,"max":6.0}"#)
    else {
        panic!("not a config.magnify message");
    };
    assert_eq!(step, Some(0.25));
    assert_eq!(max, Some(6.0));
}

#[test]
fn a_layout_carries_whether_the_window_was_drawn_square() {
    // Smart radius. The shell knows which window is alone on its
    // workspace and the compositor does not, so the answer travels with
    // the rectangle rather than being worked out again on the other side.
    let Request::ViewLayout(layout) = parse(
        r#"{"type":"view.layout","id":3,"x":0,"y":0,"width":100,"height":100,"square":true}"#,
    ) else {
        panic!("not a view.layout message");
    };
    assert!(layout.square);

    // Absent is a window with the configured corner, which is most of
    // them and every window an older shell sends.
    let Request::ViewLayout(layout) =
        parse(r#"{"type":"view.layout","id":3,"x":0,"y":0,"width":100,"height":100}"#)
    else {
        panic!("not a view.layout message");
    };
    assert!(!layout.square);
}

/// A network passphrase must not be printable by accident either. The
/// lock password is wrapped in `Secret`; this one is a plain `Option` the
/// `Debug` for `Request` has to redact, because both `apply`'s locked
/// refusals and the IPC debug transcript print a whole request.
#[test]
fn a_network_passphrase_does_not_print_itself() {
    let request = Request::NetworkConnect {
        ssid: "kitchen".to_owned(),
        passphrase: Some("hunter2".to_owned()),
    };
    let printed = format!("{request:?}");
    assert!(!printed.contains("hunter2"), "{printed}");
    assert!(printed.contains("<secret>"), "{printed}");
    assert!(printed.contains("kitchen"), "{printed}");
}

/// The saved session and a host command line must not be printable either.
/// `session.save`'s `state` is the same window-title/layout blob the
/// `session.restore` event keeps off the broadcast channel, and
/// `shell.exec`'s `command` is an arbitrary line handed to `/bin/sh` — paths,
/// URLs, inline tokens. Both are logged whole at debug on every message
/// (`ipc.rs`) and whole again when `apply` refuses one against a locked
/// session, so the `Debug` blanks them by variant. `shell.command` is not
/// blanked: it is a fixed shell verb, announced verbatim as the public
/// `shell.command` event.
#[test]
fn a_saved_session_or_host_command_does_not_print_itself() {
    let save = Request::SessionSave {
        state: r#"{"views":[{"title":"secret window"}]}"#.to_owned(),
    };
    let printed = format!("{save:?}");
    assert!(!printed.contains("secret window"), "{printed}");
    assert!(printed.contains("<secret>"), "{printed}");
    assert!(printed.contains("session.save"), "{printed}");

    let exec = Request::ShellExec {
        command: "curl https://example.invalid/?token=hunter2".to_owned(),
    };
    let printed = format!("{exec:?}");
    assert!(!printed.contains("hunter2"), "{printed}");
    assert!(!printed.contains("example.invalid"), "{printed}");
    assert!(printed.contains("<secret>"), "{printed}");
    assert!(printed.contains("shell.exec"), "{printed}");

    // A shell verb is a public name, not a command line: it prints, so a
    // refusal against a locked session still says what was asked for.
    let verb = Request::ShellCommand {
        command: "workspace.switch".to_owned(),
        args: vec!["2".to_owned()],
    };
    let printed = format!("{verb:?}");
    assert!(printed.contains("workspace.switch"), "{printed}");
}

#[test]
fn remaining_view_session_service_and_config_requests_parse_with_defaults() {
    assert_eq!(
        parse(r#"{"type":"view.tearing","id":4,"tearing":true}"#),
        Request::ViewTearing {
            id: 4,
            tearing: true
        }
    );
    assert_eq!(
        parse(r#"{"type":"view.idle_inhibit","id":4,"inhibit":false}"#),
        Request::ViewIdleInhibit {
            id: 4,
            inhibit: false
        }
    );
    assert_eq!(
        parse(r#"{"type":"view.confine_pointer","id":4,"confine":true}"#),
        Request::ViewConfinePointer {
            id: 4,
            confine: true
        }
    );
    assert_eq!(
        parse(r#"{"type":"view.anr_resolve","id":4,"action":"wait"}"#),
        Request::ViewAnrResolve {
            id: 4,
            action: "wait".into()
        }
    );
    assert_eq!(
        parse(r#"{"type":"view.decorations","id":4}"#),
        Request::ViewDecorations {
            id: 4,
            decorate: None
        }
    );
    assert_eq!(
        parse(r#"{"type":"view.decorations","id":4,"decorate":false}"#),
        Request::ViewDecorations {
            id: 4,
            decorate: Some(false)
        }
    );
    assert_eq!(
        parse(r#"{"type":"background.focus"}"#),
        Request::BackgroundFocus
    );
    assert_eq!(
        parse(r#"{"type":"screencast.rect","x":1,"y":2,"width":3,"height":4}"#),
        Request::ScreencastRect {
            x: 1,
            y: 2,
            width: 3,
            height: 4
        }
    );
    assert_eq!(parse(r#"{"type":"session.lock"}"#), Request::SessionLock);
    assert_eq!(
        parse(r#"{"type":"session.lock.drawn","generation":9}"#),
        Request::SessionLockDrawn { generation: 9 }
    );
    assert!(matches!(
        parse(r#"{"type":"session.unlock","generation":9,"password":"pw"}"#),
        Request::SessionUnlock { generation: 9, .. }
    ));
    assert_eq!(
        parse(r#"{"type":"notification.list"}"#),
        Request::NotificationList
    );
    assert_eq!(
        parse(r#"{"type":"notification.forget"}"#),
        Request::NotificationForget { id: None }
    );
    assert_eq!(
        parse(r#"{"type":"notification.forget","id":11}"#),
        Request::NotificationForget { id: Some(11) }
    );
    assert_eq!(
        parse(r#"{"type":"tray.menu.click","id":":1.2/item","item":5}"#),
        Request::TrayMenuClick {
            id: ":1.2/item".into(),
            item: 5
        }
    );
    assert_eq!(
        parse(r#"{"type":"tray.menu.closed","id":":1.2/item"}"#),
        Request::TrayMenuClosed {
            id: ":1.2/item".into()
        }
    );
    // A key names the row it happened to, and one that moved the keyboard
    // without landing on a row — Escape — leaves the field out rather than
    // inventing one.
    assert_eq!(
        parse(r#"{"type":"tray.menu.key","id":":1.2/item","key":"down","item":5}"#),
        Request::TrayMenuKey {
            id: ":1.2/item".into(),
            key: "down".into(),
            item: Some(5)
        }
    );
    assert_eq!(
        parse(r#"{"type":"tray.menu.key","id":":1.2/item","key":"escape"}"#),
        Request::TrayMenuKey {
            id: ":1.2/item".into(),
            key: "escape".into(),
            item: None
        }
    );
    assert_eq!(
        parse(r#"{"type":"clipboard.query"}"#),
        Request::ClipboardQuery
    );
    assert_eq!(
        parse(r#"{"type":"clipboard.paste","id":2}"#),
        Request::ClipboardPaste { id: 2 }
    );
    assert_eq!(
        parse(r#"{"type":"clipboard.forget"}"#),
        Request::ClipboardForget { id: None }
    );
    assert_eq!(
        parse(r#"{"type":"launcher.query"}"#),
        Request::LauncherQuery { filter: None }
    );
    assert_eq!(
        parse(r#"{"type":"launcher.query","filter":"foot"}"#),
        Request::LauncherQuery {
            filter: Some("foot".into())
        }
    );
    assert_eq!(
        parse(r#"{"type":"launcher.launch","id":1,"generation":3}"#),
        Request::LauncherLaunch {
            id: 1,
            generation: 3
        }
    );
    assert_eq!(
        parse(r#"{"type":"mpris.control","action":"play-pause"}"#),
        Request::MprisControl {
            action: "play-pause".into()
        }
    );

    // Toggle / single-field config setters.
    assert_eq!(
        parse(r#"{"type":"config.logo"}"#),
        Request::ConfigLogo { enabled: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.tutorial","enabled":false}"#),
        Request::ConfigTutorial {
            enabled: Some(false)
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.tiling_mode","mode":"bsp"}"#),
        Request::ConfigTilingMode {
            mode: Some("bsp".into())
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.layout","layout":"scrolling"}"#),
        Request::ConfigLayout {
            layout: Some("scrolling".into())
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.focus_crosses_outputs"}"#),
        Request::ConfigFocusCrossesOutputs { enabled: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.osk","mode":"manual"}"#),
        Request::ConfigOsk {
            mode: Some("manual".into())
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.tray","enabled":true}"#),
        Request::ConfigTray {
            enabled: Some(true)
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.clipboard_history","limit":50}"#),
        Request::ConfigClipboardHistory { limit: Some(50) }
    );
    assert_eq!(
        parse(r#"{"type":"config.icon_theme","theme":"Papirus"}"#),
        Request::ConfigIconTheme {
            theme: Some("Papirus".into())
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.bar","mode":"auto"}"#),
        Request::ConfigBar {
            mode: Some("auto".into())
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.bar_blur","enabled":false}"#),
        Request::ConfigBarBlur {
            enabled: Some(false)
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.group","auto_group":true}"#),
        Request::ConfigGroup {
            auto_group: Some(true)
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.clock","locale":"de-DE","hour12":false,"format":"%H:%M"}"#),
        Request::ConfigClock {
            locale: Some("de-DE".into()),
            hour12: Some(false),
            format: Some("%H:%M".into()),
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.opacity","active":0.95,"inactive":0.8,"fullscreen":1.0}"#),
        Request::ConfigOpacity {
            active: Some(0.95),
            inactive: Some(0.8),
            fullscreen: Some(1.0),
        }
    );
    assert_eq!(
        parse(r#"{"type":"config.decorations","mode":"client"}"#),
        Request::ConfigDecorations {
            mode: Some("client".into())
        }
    );
    assert_eq!(
        parse(r#"{"type":"extensions.query"}"#),
        Request::ExtensionsQuery
    );
    assert_eq!(
        parse(r#"{"type":"extensions.reload"}"#),
        Request::ExtensionsReload { id: None }
    );
    assert_eq!(
        parse(r#"{"type":"extensions.reload","id":"workspace-pill"}"#),
        Request::ExtensionsReload {
            id: Some("workspace-pill".into())
        }
    );
    assert_eq!(
        parse(
            r#"{"type":"config.extensions","enabled":true,"hot_reload":false,"enable":["a"],"disable":["b"]}"#
        ),
        Request::ConfigExtensions {
            enabled: Some(true),
            hot_reload: Some(false),
            enable: Some(vec!["a".into()]),
            disable: Some(vec!["b".into()]),
        }
    );
}

#[test]
fn request_ignores_unknown_fields_and_resolves_frame_and_scale_bounds() {
    assert_eq!(
        parse(r#"{"type":"view.focus","id":5,"from_newer_shell":123}"#),
        Request::ViewFocus { id: 5 }
    );

    let Request::ViewLayout(layout) = parse(
        r#"{"type":"view.layout","id":3,"x":10,"y":20,"width":200,"height":100,"frame":{"x":8,"y":18,"width":204,"height":104},"scale":0.0001}"#,
    ) else {
        panic!("not view.layout");
    };
    let resolved = layout.resolve(Box::new(0, 0, 50, 50)).expect("valid");
    assert_eq!(layout.frame, Some(Box::new(8, 18, 204, 104)));
    assert!((resolved.scale - 0.0001).abs() < 1e-9);

    let Request::ViewLayout(too_large_scale) =
        parse(r#"{"type":"view.layout","id":3,"scale":1.0001}"#)
    else {
        panic!("not view.layout");
    };
    assert_eq!(
        too_large_scale
            .resolve(Box::new(0, 0, 50, 50))
            .unwrap()
            .scale,
        1.0
    );
}

/// The one-pass decoder's view of the message, or `None` when the tagged enum
/// refuses it — the oracle these two tests measure the fast path against.
fn enum_path(raw: &str) -> Option<ViewLayout> {
    match serde_json::from_str::<Request>(raw) {
        Ok(Request::ViewLayout(layout)) => Some(layout),
        Ok(other) => panic!("{raw} is not a layout message: {other:?}"),
        Err(_) => None,
    }
}

/// Every message the fast path accepts has to land on exactly the value the
/// tagged enum produces, or the two decoders have drifted apart.
#[test]
fn the_one_pass_layout_decoder_reads_what_the_enum_reads() {
    let cases = [
        // The ordinary message: an id and the four coordinates.
        r#"{"type":"view.layout","id":3,"x":10,"y":20,"width":800,"height":600}"#,
        // Everything set, including the nested clip and frame rectangles.
        r#"{"type":"view.layout","id":3,"x":10,"y":20,"width":800,"height":600,"scale":0.5,"clip":{"height":40},"frame":{"x":0,"y":0,"width":804,"height":604},"floating":true,"square":true}"#,
        // Nothing but the id: every coordinate keeps the view's current value.
        r#"{"type":"view.layout","id":3}"#,
        // A present zero, which is not the same as an absent coordinate.
        r#"{"type":"view.layout","id":3,"x":0,"width":0}"#,
        // A key no layout message has ever carried, which is tolerated.
        r#"{"type":"view.layout","id":3,"width":800,"from_newer_shell":1}"#,
        // The tag written after the fields it names. A JSON object has no
        // order, and the message is not the fast path's to reject for that.
        r#"{"id":3,"width":800,"type":"view.layout"}"#,
    ];

    for raw in cases {
        let fast = decode_view_layout(raw.as_bytes());
        assert!(fast.is_some(), "{raw} did not take the one-pass path");
        assert_eq!(fast, enum_path(raw), "{raw}");
    }
}

/// Declining is not refusing: a message the fast path will not vouch for goes
/// to the enum, which is what decides — and reports — in the end.
#[test]
fn the_one_pass_layout_decoder_declines_what_it_cannot_vouch_for() {
    for raw in [
        // Another type, including one whose payload names this one.
        r#"{"type":"view.focus","id":3}"#,
        r#"{"type":"shell.command","command":"view.layout","args":[]}"#,
        // A tag the JSON parser has to unescape: it still parses, it just does
        // not borrow, and the fast path only reads what borrows.
        r#"{"type":"view.la\u0079out","id":3,"width":800}"#,
        // Bodies the enum refuses, which is where their error text comes from.
        r#"{"type":"view.layout","id":"three"}"#,
        r#"{"type":"view.layout","id":4294967297}"#,
        r#"{"type":"view.layout","id":3,"width":800,"width":900}"#,
        // Not JSON at all, and JSON that is not an object.
        "{ nope",
        "[]",
    ] {
        assert!(
            decode_view_layout(raw.as_bytes()).is_none(),
            "{raw} was accepted by the one-pass decoder"
        );
    }

    // The escaped tag is the case worth pinning: the fast path gives up on it,
    // and the message is a layout message all the same.
    assert!(enum_path(r#"{"type":"view.la\u0079out","id":3,"width":800}"#).is_some());
    // And a declined message is still decoded by the enum.
    assert_eq!(
        enum_path(r#"{"type":"view.layout","id":3,"width":800,"width":900}"#),
        None,
        "a duplicate field is a bad body"
    );
}

/// The gate declines a large non-layout message without paying the tag read,
/// and a layout name buried in a large payload still declines at `wire_type`
/// rather than being mistaken for the tag. A `session.save` at the framing
/// cap is the shape that matters: the gate used to walk it offset by offset.
#[test]
fn the_one_pass_gate_stays_closed_on_large_non_layout_messages() {
    let filler = "v".repeat(1 << 20);
    let buried = format!(r#"{{"type":"session.save","state":"{filler}view.layout"}}"#);
    assert!(decode_view_layout(buried.as_bytes()).is_none());
    assert!(matches!(
        crate::parse(buried.as_bytes()),
        Ok(crate::Request::SessionSave { .. })
    ));

    let plain = format!(r#"{{"type":"session.save","state":"{filler}"}}"#);
    assert!(decode_view_layout(plain.as_bytes()).is_none());
}

#[test]
fn retained_config_values_over_the_cap_are_parse_errors() {
    // theme, rules, layer_rules, workspaces and wallpaper_options are retained
    // whole, deep-cloned on every notify_config and persisted by config.save.
    // bar_widgets and bar_items are retained the same way (in
    // `Config::bar_widgets` / `bar_items`, re-broadcast by `notify_config`),
    // so they take the same bound. A ~1MiB document (the framing ceiling)
    // must not get in that door, and
    // neither must one nested past the depth cap.
    let big = "x".repeat(MAX_CONFIG_VALUE_BYTES + 1);
    for (wire, field) in [
        ("config.theme", "value"),
        ("config.rules", "value"),
        ("config.layer_rules", "rules"),
        ("config.workspaces", "rules"),
        ("config.wallpaper_options", "options"),
        ("config.bar_widgets", "widgets"),
        ("config.bar_items", "items"),
    ] {
        let msg = format!(r#"{{"type":"{wire}","{field}":"{big}"}}"#);
        let error = crate::parse(msg.as_bytes()).unwrap_err();
        let crate::ParseError::BadBody { name, message } = error else {
            panic!("{wire}: should be a bad body, not {error:?}");
        };
        assert_eq!(name, wire);
        assert!(message.contains("bytes"), "{wire}: {message}");
        assert!(
            message.contains(&MAX_CONFIG_VALUE_BYTES.to_string()),
            "{wire}: {message}"
        );
    }

    // Depth: 33 levels of array nesting inside the value (the root is level 0).
    let deep = format!(
        "{}1{}",
        "[".repeat(MAX_CONFIG_VALUE_DEPTH + 1),
        "]".repeat(MAX_CONFIG_VALUE_DEPTH + 1)
    );
    let msg = format!(r#"{{"type":"config.rules","value":{deep}}}"#);
    let error = crate::parse(msg.as_bytes()).unwrap_err();
    let crate::ParseError::BadBody { name, message } = error else {
        panic!("deep rules: should be a bad body, not {error:?}");
    };
    assert_eq!(name, "config.rules");
    assert!(message.contains("nested deeper"), "{message}");

    // The bar lists take the depth bound too.
    for (wire, field) in [
        ("config.bar_widgets", "widgets"),
        ("config.bar_items", "items"),
    ] {
        let msg = format!(r#"{{"type":"{wire}","{field}":{deep}}}"#);
        let error = crate::parse(msg.as_bytes()).unwrap_err();
        let crate::ParseError::BadBody { name, message } = error else {
            panic!("deep {wire}: should be a bad body, not {error:?}");
        };
        assert_eq!(name, wire);
        assert!(message.contains("nested deeper"), "{wire}: {message}");
    }

    // At the caps, not over them, parses: a string whose serialised form is
    // exactly the byte cap, and nesting exactly at the depth cap.
    let at_cap = "x".repeat(MAX_CONFIG_VALUE_BYTES - 2); // quotes
    let msg = format!(r#"{{"type":"config.theme","value":"{at_cap}"}}"#);
    let parsed = crate::parse(msg.as_bytes());
    assert!(
        matches!(parsed, Ok(Request::ConfigTheme { .. })),
        "at-cap theme should parse: {parsed:?}"
    );
    // Depth is counted from the value's own root: a value nested
    // MAX_CONFIG_VALUE_DEPTH deep parses; one more level does not (above).
    let at_depth = format!(
        "{}1{}",
        "[".repeat(MAX_CONFIG_VALUE_DEPTH),
        "]".repeat(MAX_CONFIG_VALUE_DEPTH)
    );
    let msg = format!(r#"{{"type":"config.rules","value":{at_depth}}}"#);
    let parsed = crate::parse(msg.as_bytes());
    assert!(
        matches!(parsed, Ok(Request::ConfigRules { .. })),
        "at-depth rules should parse: {parsed:?}"
    );

    // Absent still clears / leaves alone, and an explicit null still reads as
    // None — the bound changed nothing about the option's meaning.
    assert_eq!(
        parse(r#"{"type":"config.theme"}"#),
        Request::ConfigTheme { value: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.theme","value":null}"#),
        Request::ConfigTheme { value: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.wallpaper_options","options":null}"#),
        Request::ConfigWallpaperOptions { options: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.bar_widgets","widgets":null}"#),
        Request::ConfigBarWidgets { widgets: None }
    );
    assert_eq!(
        parse(r#"{"type":"config.bar_items"}"#),
        Request::ConfigBarItems { items: None }
    );
    // Ordinary small payloads are untouched.
    assert_eq!(
        parse(r#"{"type":"config.layer_rules","rules":[{"match":{"namespace":"bar"}}]}"#),
        Request::ConfigLayerRules {
            rules: Some(serde_json::json!([{"match":{"namespace":"bar"}}]))
        }
    );
}
