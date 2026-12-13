// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;

use super::socket::*;
use super::*;

fn build(args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let invocation = parse_args(&args)?.expect("not --help");
    Ok(invocation.message.unwrap_or_default())
}

fn value(args: &[&str]) -> Value {
    serde_json::from_str(&build(args).expect("should build")).expect("should be JSON")
}

/// The whole parse, for the tests that are about options rather than the
/// message they build.
fn invocation(args: &[&str]) -> Invocation {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    parse_args(&args)
        .expect("should parse")
        .expect("not --help")
}

#[test]
fn a_type_and_its_fields_become_the_message() {
    assert_eq!(
        value(&["-t", "view.focus", "--id", "12"]),
        serde_json::json!({"type": "view.focus", "id": 12})
    );
}

#[test]
fn config_gaps_builds_a_number_not_a_string() {
    assert_eq!(
        value(&["-t", "config.gaps", "--inner", "15"]),
        serde_json::json!({"type": "config.gaps", "inner": 15})
    );
    assert_eq!(
        value(&[
            "-t",
            "config.gaps",
            "--inner",
            "15",
            "--outer",
            "4",
            "--smart",
            "true"
        ]),
        serde_json::json!({
            "type": "config.gaps", "inner": 15, "outer": 4, "smart": true
        })
    );
}

#[test]
fn config_border_builds_a_number_not_a_string() {
    assert_eq!(
        value(&[
            "-t",
            "config.border",
            "--radius",
            "12",
            "--width",
            "3",
            "--smart",
            "true"
        ]),
        serde_json::json!({
            "type": "config.border", "radius": 12, "width": 3, "smart": true
        })
    );
}

#[test]
fn config_cursor_builds_a_number_not_a_string() {
    assert_eq!(
        value(&["-t", "config.cursor", "--hide_after_ms", "0"]),
        serde_json::json!({"type": "config.cursor", "hide_after_ms": 0})
    );
    assert_eq!(
        value(&[
            "-t",
            "config.cursor",
            "--hide_after_ms",
            "2000",
            "--hide_on_key_press",
            "false"
        ]),
        serde_json::json!({
            "type": "config.cursor",
            "hide_after_ms": 2000,
            "hide_on_key_press": false
        })
    );
    // Bare is the toggle.
    assert_eq!(
        value(&["-t", "config.cursor"]),
        serde_json::json!({"type": "config.cursor"})
    );
    // The rest of the block rides the same way: strings as strings,
    // numbers as numbers.
    assert_eq!(
        value(&[
            "-t",
            "config.cursor",
            "--theme",
            "Adwaita",
            "--size",
            "24",
            "--follow_mouse",
            "true",
            "--follow_mouse_threshold",
            "1.5",
            "--follow_mouse_shrink",
            "4.0",
        ]),
        serde_json::json!({
            "type": "config.cursor",
            "theme": "Adwaita",
            "size": 24,
            "follow_mouse": true,
            "follow_mouse_threshold": 1.5,
            "follow_mouse_shrink": 4.0,
        })
    );
}

/// The shell-carried setters build their fields like everything else:
/// numbers as numbers, booleans as booleans, and a list handed over as
/// a list is not wrapped in another one.
#[test]
fn config_shell_setters_build_their_fields() {
    assert_eq!(
        value(&[
            "-t",
            "config.motion",
            "--enabled",
            "false",
            "--duration",
            "120",
            "--ease",
            "linear",
        ]),
        serde_json::json!({
            "type": "config.motion",
            "enabled": false,
            "duration": 120,
            "ease": "linear",
        })
    );
    assert_eq!(
        value(&[
            "-t",
            "config.bar_widgets",
            "--widgets",
            r#"[{"type":"disk","path":"/home"},{"type":"volume"}]"#,
        ]),
        serde_json::json!({
            "type": "config.bar_widgets",
            "widgets": [{"type": "disk", "path": "/home"}, {"type": "volume"}],
        })
    );
    assert_eq!(
        value(&[
            "-t",
            "config.bar_items",
            "--items",
            r#"["clock",{"type":"mpris"}]"#,
        ]),
        serde_json::json!({
            "type": "config.bar_items",
            "items": ["clock", {"type": "mpris"}],
        })
    );
    assert_eq!(
        value(&["-t", "config.tray"]),
        serde_json::json!({"type": "config.tray"})
    );
    assert_eq!(
        value(&["-t", "config.opacity", "--active", "0.9"]),
        serde_json::json!({"type": "config.opacity", "active": 0.9})
    );
    // The wallpaper extension's options are a document, not a word: the
    // typed CLI has to keep the object an object rather than quoting it
    // into a string, which is the one name `config.keyboard`'s xkb
    // `options` shares with it and the reason that row carries its own
    // string override.
    assert_eq!(
        value(&[
            "-t",
            "config.wallpaper_options",
            "--options",
            r#"{"duration":30}"#,
        ]),
        serde_json::json!({
            "type": "config.wallpaper_options",
            "options": {"duration": 30},
        })
    );
    // And the xkb spelling keeps its commas-and-colons text, where a
    // JSON read would have come apart on the colon.
    assert_eq!(
        value(&[
            "-t",
            "config.keyboard",
            "--options",
            "ctrl:swapcaps",
            "--rules",
            "evdev",
        ]),
        serde_json::json!({
            "type": "config.keyboard",
            "options": "ctrl:swapcaps",
            "rules": "evdev",
        })
    );
    // The late arrivals ride the same rule: the field lists have to
    // know a field before the typed CLI can send it, which is how the
    // idle dim pair and the border's drift switch were unreachable from
    // here while `--raw` could send them.
    assert_eq!(
        value(&["-t", "config.border", "--animated", "true",]),
        serde_json::json!({"type": "config.border", "animated": true})
    );
    assert_eq!(
        value(&[
            "-t",
            "config.idle",
            "--dim_after",
            "120",
            "--dim_floor",
            "0.25",
        ]),
        serde_json::json!({
            "type": "config.idle",
            "dim_after": 120,
            "dim_floor": 0.25,
        })
    );
}

/// The setters with machinery behind them build their fields like
/// everything else — and their words stay words: a layout, a device key
/// or a lock command that happens to parse as JSON must still go on
/// the wire as a string.
#[test]
fn config_machinery_setters_build_their_fields() {
    assert_eq!(
        value(&[
            "-t",
            "config.idle",
            "--lock_after",
            "600",
            "--lock_command",
            "swaylock",
        ]),
        serde_json::json!({
            "type": "config.idle",
            "lock_after": 600,
            "lock_command": "swaylock",
        })
    );
    assert_eq!(
        value(&["-t", "config.lid", "--action", "lock"]),
        serde_json::json!({"type": "config.lid", "action": "lock"})
    );
    assert_eq!(
        value(&[
            "-t",
            "config.keyboard",
            "--layout",
            "de",
            "--repeat_rate",
            "30",
        ]),
        serde_json::json!({
            "type": "config.keyboard",
            "layout": "de",
            "repeat_rate": 30,
        })
    );
    assert_eq!(
        value(&[
            "-t",
            "config.input",
            "--device",
            "046d:c52b:USB Receiver",
            "--tap",
            "true",
            "--accel_profile",
            "adaptive",
        ]),
        serde_json::json!({
            "type": "config.input",
            "device": "046d:c52b:USB Receiver",
            "tap": true,
            "accel_profile": "adaptive",
        })
    );
    assert_eq!(
        value(&[
            "-t",
            "config.notifications",
            "--sound_file",
            "/sounds/notify.ogg",
            "--history",
            "5",
        ]),
        serde_json::json!({
            "type": "config.notifications",
            "sound_file": "/sounds/notify.ogg",
            "history": 5,
        })
    );
    assert_eq!(
        value(&["-t", "config.magnify", "--step", "0.25"]),
        serde_json::json!({"type": "config.magnify", "step": 0.25})
    );
}

#[test]
fn values_are_json_where_they_are_json_and_text_where_they_are_not() {
    assert_eq!(
        value(&["-t", "output.hdr", "--name", "DP-1", "--enabled", "false"]),
        serde_json::json!({"type": "output.hdr", "name": "DP-1", "enabled": false})
    );
}

#[test]
fn a_flag_with_nothing_after_it_is_true() {
    assert_eq!(
        value(&["-t", "view.fullscreen", "--id", "3", "--fullscreen"]),
        serde_json::json!({"type": "view.fullscreen", "id": 3, "fullscreen": true})
    );
}

#[test]
fn joined_and_separated_flags_are_the_same_flag() {
    assert_eq!(
        value(&["-t=view.focus", "--id=12"]),
        value(&["-t", "view.focus", "--id", "12"])
    );
}

#[test]
fn a_negative_number_is_a_value_and_not_an_option() {
    // The complaint is the observation: it names the number as a bad id,
    // where a parse that mistook it for a flag would have complained
    // about the flag. `-1` is taken as `--id`'s value — which is what
    // this test is about — and refused as the out-of-range id the wire no
    // longer truncates.
    let complaint = build(&["-t", "view.focus", "--id", "-1"]).unwrap_err();
    assert!(complaint.contains("view id -1 is outside"), "{complaint}");
}

#[test]
fn a_dotted_field_builds_the_object_it_names() {
    assert_eq!(
        value(&[
            "-t",
            "output.configure",
            "--name",
            "DP-1",
            "--mode.width",
            "2560",
            "--mode.height",
            "1440",
        ]),
        serde_json::json!({
            "type": "output.configure",
            "name": "DP-1",
            "mode": {"width": 2560, "height": 1440},
        })
    );
}

#[test]
fn a_list_field_is_a_list_with_one_value_in_it() {
    assert_eq!(
        value(&[
            "-t",
            "shell.command",
            "--command",
            "output.focus",
            "--args",
            "right"
        ]),
        serde_json::json!({
            "type": "shell.command",
            "command": "output.focus",
            "args": ["right"],
        })
    );
}

#[test]
fn a_list_field_collects() {
    assert_eq!(
        value(&[
            "-t",
            "shell.command",
            "--command",
            "view.move",
            "--args",
            "left",
            "--args",
            "2",
        ]),
        serde_json::json!({
            "type": "shell.command",
            "command": "view.move",
            // Text, not the number 2: `args` is a list of strings, and a
            // number there is a message the compositor refuses.
            "args": ["left", "2"],
        })
    );
}

#[test]
fn a_list_given_as_a_list_is_not_wrapped_in_another_one() {
    // The documented spelling, and the one the help text asks for:
    // `--rects '[{...}]'` is the whole list. Pushed whole it became
    // `[[{...}]]`, which the compositor refuses — so the line printed in
    // the hint exited 2.
    assert_eq!(
        value(&[
            "-t",
            "shell.overlay",
            "--rects",
            r#"[{"x":0,"y":0,"width":10,"height":10}]"#,
        ]),
        serde_json::json!({
            "type": "shell.overlay",
            "rects": [{"x": 0, "y": 0, "width": 10, "height": 10}],
        })
    );
}

#[test]
fn a_list_given_as_a_list_still_collects() {
    // Two of them concatenate rather than nest, which is the same rule the
    // repeated `--args` follows.
    assert_eq!(
        value(&[
            "-t",
            "shell.overlay",
            "--rects",
            r#"[{"x":0,"y":0,"width":10,"height":10}]"#,
            "--rects",
            r#"{"x":1,"y":1,"width":2,"height":2}"#,
        ]),
        serde_json::json!({
            "type": "shell.overlay",
            "rects": [
                {"x": 0, "y": 0, "width": 10, "height": 10},
                {"x": 1, "y": 1, "width": 2, "height": 2},
            ],
        })
    );
}

#[test]
fn a_verb_that_takes_no_arguments_needs_no_args() {
    assert_eq!(
        value(&["-t", "shell.command", "--command", "layout.overview"]),
        serde_json::json!({"type": "shell.command", "command": "layout.overview"})
    );
}

#[test]
fn a_misspelled_field_is_refused_rather_than_dropped() {
    // serde ignores what it does not recognise, so without this check
    // `--visable false` would send view.visible with its default — which
    // is `true`, the opposite of what was asked for, reported as success.
    let complaint = build(&["-t", "view.visible", "--id", "1", "--visable", "false"])
        .expect_err("should be refused");
    assert!(complaint.contains("has no field `visable`"), "{complaint}");
    assert!(complaint.contains("visible"), "{complaint}");
}

#[test]
fn a_launcher_filter_is_text_even_when_it_looks_like_a_number() {
    // Somebody filtering for the application called "3000" is not
    // sending a number, and the compositor refused one that arrived as
    // JSON.
    assert_eq!(
        value(&["-t", "launcher.query", "--filter", "3000"]),
        serde_json::json!({"type": "launcher.query", "filter": "3000"})
    );
    // The power profile's names are words, which never parsed as JSON to
    // begin with — this one only guards the table.
    assert_eq!(
        value(&["-t", "power.profile", "--profile", "balanced"]),
        serde_json::json!({"type": "power.profile", "profile": "balanced"})
    );
}

#[test]
fn a_tray_id_is_text_even_when_it_looks_like_a_number() {
    // Every other `--id` on this socket is a window number, so the
    // global table cannot say this — putting it there turned
    // `view.focus --id 12` into a string and refused the most common
    // message there is. The tray's own entries carry it, and `--id 42`
    // names the item called "42".
    assert_eq!(
        value(&["-t", "tray.activate", "--id", "42"]),
        serde_json::json!({"type": "tray.activate", "id": "42"})
    );
    assert_eq!(
        value(&["-t", "tray.menu.click", "--id", "42", "--item", "3"]),
        serde_json::json!({"type": "tray.menu.click", "id": "42", "item": 3})
    );
    assert_eq!(
        value(&["-t", "tray.menu.closed", "--id", "42"]),
        serde_json::json!({"type": "tray.menu.closed", "id": "42"})
    );
    assert_eq!(
        value(&["-t", "tray.scroll", "--id", "42", "--delta", "1"]),
        serde_json::json!({"type": "tray.scroll", "id": "42", "delta": 1})
    );
    // And the numeric ids are still numbers, which is the property the
    // global list would have broken.
    assert_eq!(
        value(&["-t", "view.focus", "--id", "42"]),
        serde_json::json!({"type": "view.focus", "id": 42})
    );
}

#[test]
fn per_type_string_fields_are_preserved_verbatim_without_json_parsing() {
    for raw_password in ["1.00", "1e2", " 123 ", "\"secret\""] {
        assert_eq!(
            value(&[
                "--password",
                raw_password,
                "--generation",
                "1",
                "-t",
                "session.unlock",
            ]),
            serde_json::json!({
                "type": "session.unlock",
                "generation": 1,
                "password": raw_password,
            })
        );
    }
}

#[test]
fn a_button_is_a_word_on_the_tray_and_a_code_on_a_pointer() {
    // `button` is a name-only table entry's problem twice over: the
    // tray's is a word and the synthetic input's is an evdev code. While
    // the global table held it, every `input.button --button 272` went
    // out as the string `"272"` and was refused as a bad body — the one
    // message a scripted click needs most.
    assert_eq!(
        value(&[
            "-t",
            "tray.activate",
            "--id",
            "some:item",
            "--button",
            "secondary"
        ]),
        serde_json::json!({"type": "tray.activate", "id": "some:item", "button": "secondary"})
    );
    assert_eq!(
        value(&["-t", "input.button", "--button", "272"]),
        serde_json::json!({"type": "input.button", "button": 272})
    );
}

#[test]
fn a_timeout_past_what_a_duration_holds_is_refused_not_a_panic() {
    // `Duration::from_secs_f64` panics above `Duration::MAX`, including at
    // `Duration::MAX.as_secs_f64()` itself (which rounds up to 2^64).
    let complaint = build(&["-t", "quit", "--timeout", "1e30"]).expect_err("should refuse");
    assert!(complaint.contains("not a length of time"), "{complaint}");
    let boundary = build(&["-t", "quit", "--timeout", "18446744073709551616"])
        .expect_err("2^64 must be refused rather than panic");
    assert!(boundary.contains("not a length of time"), "{boundary}");
    // One the duration holds but the clock may not is still accepted
    // here; `run` treats a deadline the clock cannot represent as no
    // deadline at all, which is what a wait that long means.
    assert!(build(&["-t", "quit", "--timeout", "1000000000000000000"]).is_ok());
}

#[test]
fn a_field_on_a_message_that_takes_none_is_refused() {
    let complaint = build(&["-t", "quit", "--now"]).expect_err("should be refused");
    assert!(complaint.contains("takes no fields"), "{complaint}");
}

#[test]
fn an_unknown_type_is_refused_before_anything_is_sent() {
    let complaint = build(&["-t", "view.teleport"]).expect_err("should be refused");
    assert!(complaint.contains("unknown message type"), "{complaint}");
}

#[test]
fn a_missing_field_is_refused_with_the_compositors_own_complaint() {
    let complaint = build(&["-t", "view.focus"]).expect_err("should be refused");
    assert!(complaint.contains("view.focus"), "{complaint}");
    assert!(complaint.contains("id"), "{complaint}");
}

#[test]
fn a_field_given_twice_is_a_mistake_and_not_the_last_one() {
    let complaint =
        build(&["-t", "view.focus", "--id", "1", "--id", "2"]).expect_err("should be refused");
    assert!(complaint.contains("twice"), "{complaint}");
}

#[test]
fn no_type_is_a_usage_error() {
    let complaint = build(&["--id", "12"]).expect_err("should be refused");
    assert!(complaint.contains("-t"), "{complaint}");
}

#[test]
fn json_is_an_option_and_not_a_field_of_the_message() {
    let parsed = invocation(&["-t", "output.query", "--json"]);
    assert!(parsed.json);
    assert_eq!(
        parsed.message.as_deref(),
        Some(r#"{"type":"output.query"}"#),
        "--json must not be sent as a field"
    );
    assert_eq!(parsed.sent, "output.query");

    // Before `-t`, which is where an option in front of the message goes.
    let early = invocation(&["--json", "-t", "output.query"]);
    assert!(early.json);
    assert_eq!(early.sent, "output.query");

    // And off unless asked for.
    assert!(!invocation(&["-t", "output.query"]).json);
    // The two output shapes are independent flags, not alternatives.
    let both = invocation(&["-t", "output.query", "--json", "--pretty"]);
    assert!(both.json && both.pretty);
}

/// `--raw` names its type inside the object, so the object `--json` prints must
/// name the same one.
#[test]
fn json_names_the_type_a_raw_message_carries() {
    let parsed = invocation(&[
        "--raw",
        r#"{"type":"view.opacity","id":3,"opacity":0.5}"#,
        "--json",
    ]);
    assert!(parsed.json);
    assert_eq!(parsed.sent, "view.opacity");
}

/// A watcher has no last event, so it has no one object to close on: `--json`
/// is refused rather than collecting an endless stream into memory.
#[test]
fn json_and_subscribe_are_refused_together() {
    let args = ["-t", "subscribe", "status.update", "--json"];
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    // `Invocation` is deliberately not `Debug` — it holds a password-carrying
    // message — so this cannot be `expect_err`.
    let complaint = match parse_args(&args) {
        Ok(_) => panic!("--json with subscribe should be refused"),
        Err(complaint) => complaint,
    };
    assert!(complaint.contains("--json"), "{complaint}");
    assert!(complaint.contains("subscribe"), "{complaint}");
}

fn shape(args: &[&str]) -> Option<(bool, Option<String>)> {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    json_shape(&args)
}

/// A usage mistake by a caller that asked for `--json` is still one object:
/// the scan finds the flag, its `--pretty` sibling and the type `-t` named,
/// whichever order they came in, so `main` can print the error in the shape
/// that caller asked to parse.
#[test]
fn a_failed_parse_still_names_its_json_shape() {
    // The mistake is after the flags; the shape is already there.
    assert_eq!(
        shape(&["--json", "-t", "view.focus"]),
        Some((false, Some("view.focus".into())))
    );
    // And before them, which is how the flags are usually typed.
    assert_eq!(
        shape(&["-t", "view.focus", "--json"]),
        Some((false, Some("view.focus".into())))
    );
    // `--pretty` rides along, joined and long spellings included.
    assert_eq!(
        shape(&["--pretty", "--type=view.focus", "--json"]),
        Some((true, Some("view.focus".into())))
    );
    // A bad value for `-t` itself: no type to name, but still an object.
    assert_eq!(shape(&["--json", "-t"]), Some((false, None)));
    // `--raw` names its type from the object it carries.
    assert_eq!(
        shape(&["--raw", r#"{"type":"view.opacity","id":3}"#, "--json"]),
        Some((false, Some("view.opacity".into())))
    );
    // The first `-t` wins, as it does for any other repeated flag's reader.
    assert_eq!(
        shape(&["--json", "-t", "view.focus", "-t", "view.query"]),
        Some((false, Some("view.focus".into())))
    );
    // Without the flag there is no shape, and the mistake stays prose.
    assert_eq!(shape(&["-t", "view.focus"]), None);
    assert_eq!(shape(&["--pretty", "-t", "view.focus"]), None);
}

#[test]
fn raw_is_sent_as_written_and_still_checked() {
    assert_eq!(
        value(&["--raw", r#"{"type":"view.opacity","id":3,"opacity":0.5}"#]),
        serde_json::json!({"type": "view.opacity", "id": 3, "opacity": 0.5})
    );
    let complaint =
        build(&["--raw", r#"{"type":"view.focus","id":"seven"}"#]).expect_err("should refuse");
    assert!(complaint.contains("view.focus"), "{complaint}");

    let multiline = build(&["--raw", "{\n  \"type\": \"view.focus\",\n  \"id\": 1\n}"])
        .expect("multiline raw JSON should parse");
    assert!(
        !multiline.contains('\n'),
        "control socket message must be single-line: {multiline:?}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&multiline).expect("valid json"),
        serde_json::json!({"type": "view.focus", "id": 1})
    );
}

#[test]
fn subscribe_sends_nothing_and_watches_what_it_was_given() {
    let args: Vec<String> = ["-t", "subscribe", "view.focused", "view.removed"]
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
    let invocation = parse_args(&args).expect("should parse").expect("not help");
    assert!(invocation.message.is_none());
    assert_eq!(invocation.watching, ["view.focused", "view.removed"]);
    assert!(matches!(invocation.reply, Reply::Stream));
}

#[test]
fn a_word_where_a_field_belongs_says_so() {
    let complaint = build(&["-t", "view.focus", "12"]).expect_err("should be refused");
    assert!(complaint.contains("--12"), "{complaint}");
}

#[test]
fn every_type_offered_is_a_type_the_compositor_knows() {
    // A renamed request fails here rather than at a prompt, and the help
    // text cannot drift from the protocol without this noticing.
    for entry in TYPES {
        let message = format!(r#"{{"type":"{}"}}"#, entry.name);
        match viewport_ipc::parse(message.as_bytes()) {
            // Missing fields are expected: this is only asking whether the
            // name is one the compositor dispatches.
            Ok(_) | Err(viewport_ipc::ParseError::BadBody { .. }) => {}
            Err(e) => panic!("{}: {e}", entry.name),
        }
    }
}

#[test]
fn the_offered_types_are_the_whole_request_set() {
    let variants = viewport_ipc::schema::request_variants();
    let declared: Vec<&str> = variants.iter().map(|v| v.wire_name).collect();
    let offered: Vec<&str> = TYPES.iter().map(|entry| entry.name).collect();
    let missing: Vec<&&str> = declared
        .iter()
        .filter(|name| !offered.contains(name))
        .collect();
    let unknown: Vec<&&str> = offered
        .iter()
        .filter(|name| !declared.contains(name))
        .collect();
    assert!(missing.is_empty(), "not offerable with -t: {missing:?}");
    assert!(unknown.is_empty(), "not a Request type: {unknown:?}");
}

#[test]
fn every_offered_field_is_a_field_of_its_request_variant() {
    let variants = viewport_ipc::schema::request_variants();
    assert_eq!(
        variants.len(),
        TYPES.len(),
        "the walk did not see every variant"
    );
    for entry in TYPES {
        let Some(variant) = variants.iter().find(|v| v.wire_name == entry.name) else {
            panic!(
                "{} is offered by -t but is not a Request variant",
                entry.name
            );
        };
        let mut offered: Vec<&str> = entry
            .fields
            .iter()
            .map(|field| field.strip_suffix(".*").unwrap_or(field))
            .collect();
        let mut accepted: Vec<&str> = variant
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        offered.sort_unstable();
        accepted.sort_unstable();
        assert_eq!(
            offered, accepted,
            "{}: the row and the variant have drifted apart",
            entry.name
        );
    }
}

/// Fields typed as a JSON document rather than as a struct with serde
/// field names. Their contents are the value's own spelling — a widget, a
/// rule set, the theme — so the walk above stops at the name; this list is
/// what says doing so was deliberate. It is checked both ways, so a
/// `Value` field added without the list, or an entry that stopped being
/// one, fails here.
const JSON_BLOB_FIELDS: &[(&str, &str)] = &[
    ("config.bar_items", "items"),
    ("config.bar_widgets", "widgets"),
    ("config.layer_rules", "rules"),
    ("config.rules", "value"),
    ("config.theme", "value"),
    ("config.wallpaper_options", "options"),
    ("config.workspaces", "rules"),
];

#[test]
fn the_json_documents_are_a_known_list() {
    let variants = viewport_ipc::schema::request_variants();
    let mut found: Vec<(String, String)> = Vec::new();
    for variant in &variants {
        for field in &variant.fields {
            if field.ty.contains("serde_json::Value") {
                found.push((variant.wire_name.to_owned(), field.name.clone()));
            }
        }
    }
    found.sort_unstable();
    let mut listed: Vec<(String, String)> = JSON_BLOB_FIELDS
        .iter()
        .map(|(variant, field)| ((*variant).to_owned(), (*field).to_owned()))
        .collect();
    listed.sort_unstable();
    assert_eq!(found, listed);
}

#[test]
fn a_read_timeout_does_not_eat_the_line_it_landed_in() {
    // `read_line` consumes as it goes, so the bytes of a half-arrived
    // message are already out of the socket when the timeout fires.
    // Dropping them truncated a long `output.layout` and left the read
    // after it looking at the tail of a message it never saw the head of.
    let (mine, theirs) = UnixStream::pair().expect("a socket pair");
    mine.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("a read timeout");
    let mut reader = BufReader::new(mine);
    let mut partial = String::new();

    (&theirs)
        .write_all(br#"{"type":"output.la"#)
        .expect("the first half");
    assert!(matches!(
        read_event(&mut reader, &mut partial),
        Ok(Incoming::Timeout)
    ));

    (&theirs).write_all(b"yout\"}\n").expect("the second half");
    let event = match read_event(&mut reader, &mut partial) {
        Ok(Incoming::Event(event)) => event,
        other => panic!("the rest of the line should have completed it: {other:?}"),
    };
    assert_eq!(kind_of(&event), "output.layout");
}

#[test]
fn a_line_past_the_cap_is_refused_instead_of_read_to_the_end() {
    // The accumulator is the caller's, so an endless line used to grow for as
    // long as the peer kept writing. The bound has to stop the read itself,
    // not just the parse that follows it.
    let mut runaway = std::io::Cursor::new(vec![b'x'; 64 * 1024]);
    let mut partial = String::new();
    match read_event_within(&mut runaway, &mut partial, 8) {
        Err(e) => assert!(
            e.contains("longer than 8 bytes"),
            "a line past the cap was read whole instead: {e}"
        ),
        other => panic!("a line past the cap was accepted: {other:?}"),
    }
    assert_eq!(
        runaway.position(),
        9,
        "the reader buffered more than cap + 1 bytes"
    );
}

#[test]
fn a_timeout_does_not_let_the_line_grow_past_the_cap() {
    // The dribble: each read fits under the cap and only the sum of them does
    // not. `partial` carrying across timeouts is what made the sum unbounded.
    let (mine, theirs) = UnixStream::pair().expect("a socket pair");
    mine.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("a read timeout");
    let mut reader = BufReader::new(mine);
    let mut partial = String::new();

    (&theirs).write_all(br#"{"type"#).expect("the first half");
    assert!(matches!(
        read_event_within(&mut reader, &mut partial, 8),
        Ok(Incoming::Timeout)
    ));
    assert_eq!(partial.len(), 6, "the half line should have been kept");

    (&theirs).write_all(b"\":\"x\"}\n").expect("the rest");
    match read_event_within(&mut reader, &mut partial, 8) {
        Err(e) => assert!(e.contains("longer than 8 bytes"), "unexpected: {e}"),
        other => panic!("the line grew past the cap across a timeout: {other:?}"),
    }
}

#[test]
fn a_line_of_exactly_the_cap_is_still_an_event() {
    // The newline gets the last byte, so the cap counts the line itself: a
    // message of exactly `max` bytes is readable and one byte more is not.
    let mut at_cap = std::io::Cursor::new(b"{\"type\":\"x\"}\n".to_vec());
    let mut partial = String::new();
    match read_event_within(&mut at_cap, &mut partial, 12) {
        Ok(Incoming::Event(event)) => assert_eq!(kind_of(&event), "x"),
        other => panic!("a line of exactly the cap was refused: {other:?}"),
    }

    let mut one_past = std::io::Cursor::new(b"{\"type\":\"x\"}\n".to_vec());
    let mut partial = String::new();
    assert!(
        read_event_within(&mut one_past, &mut partial, 11).is_err(),
        "a line one byte past the cap was accepted"
    );
}

#[test]
fn the_barrier_is_a_message_the_compositor_runs_nothing_for() {
    // It has to be refused — that refusal is the round trip — and the
    // refusal has to name it, because that is what tells the barrier's own
    // error apart from the error of the message in front of it. A build
    // that grew a request by this name would break both.
    match viewport_ipc::parse(BARRIER.trim().as_bytes()) {
        Err(viewport_ipc::ParseError::UnknownType { name }) => {
            assert_eq!(name, BARRIER_CONTEXT);
        }
        other => panic!("the barrier must be refused before dispatch: {other:?}"),
    }
}

/// A fake compositor listening on `path`, reachable only by this user — what
/// `--socket` insists on before it connects at all.
fn listen(path: &Path) -> std::os::unix::net::UnixListener {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let listener = UnixListener::bind(path).expect("a socket");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .expect("a mode only this user can reach");
    listener
}

/// The invocation `run` is handed: one message nothing answers, at `socket`,
/// waiting `timeout` for the barrier behind it.
fn sending(socket: &Path, sent: &str, timeout: Duration) -> Invocation {
    Invocation {
        message: Some(format!(r#"{{"type":"{sent}","id":1}}"#)),
        watching: Vec::new(),
        reply: Reply::None,
        socket: Some(socket.to_path_buf()),
        timeout: Some(timeout),
        pretty: false,
        json: false,
        sent: sent.to_owned(),
    }
}

#[test]
fn a_barrier_that_never_comes_back_is_a_failure() {
    // A compositor that took the connection and then said nothing: wedged,
    // or still working on the message in front of the barrier. Nothing in
    // that is an answer, so exit 0 would claim the message was handled when
    // the client has no idea — the same lie as exiting 0 for a read error.
    let dir = scratch("barrier-unanswered");
    let socket = dir.join("viewport-unanswered.sock");
    let listener = listen(&socket);
    let held = std::thread::spawn(move || {
        let (_stream, _) = listener.accept().expect("a client");
        // Held open past the client's own wait: a close is an answer, and the
        // point of this one is that no answer arrives.
        std::thread::sleep(Duration::from_millis(500));
    });

    let mut printed = Printer::new(false, false);
    let complaint = run(
        sending(&socket, "view.visible", Duration::from_millis(100)),
        &mut printed,
    )
    .expect_err("a silence is not the message having been taken");
    assert!(complaint.contains("view.visible"), "{complaint}");
    assert!(complaint.contains("confirm"), "{complaint}");

    held.join().expect("the fake compositor");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_barrier_that_comes_back_is_the_message_having_been_handled() {
    // The other side of the same wait: the barrier's own refusal is the
    // proof, and it still has to read as success.
    let dir = scratch("barrier-answered");
    let socket = dir.join("viewport-answered.sock");
    let listener = listen(&socket);
    let answered = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("a client");
        let mut reader = BufReader::new(stream.try_clone().expect("a clone"));
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let barrier = line.contains(BARRIER_CONTEXT);
            line.clear();
            if barrier {
                let refusal = format!(
                    r#"{{"type":"error","context":"{BARRIER_CONTEXT}","message":"no message by that name"}}"#
                );
                (&stream)
                    .write_all(format!("{refusal}\n").as_bytes())
                    .expect("the barrier's refusal");
                return;
            }
        }
    });

    let mut printed = Printer::new(false, false);
    run(
        sending(&socket, "view.visible", Duration::from_secs(2)),
        &mut printed,
    )
    .expect("the barrier's own refusal is the message having been taken");

    answered.join().expect("the fake compositor");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_query_waits_for_the_event_that_answers_it() {
    assert!(matches!(
        reply_for("output.query"),
        Reply::First("output.layout")
    ));
    assert!(matches!(reply_for("view.query"), Reply::Until(_)));
    assert!(matches!(reply_for("view.focus"), Reply::None));
}

/// A directory of this test's own, so the real XDG runtime directory is
/// never touched.
///
/// It lives under `/tmp`, not under `std::env::temp_dir()`: `TMPDIR` is easily a
/// per-profile cache path longer than the ~108-byte `sun_path` limit, and a
/// bind that fails over the length of the directory is a test failing for where
/// it ran rather than for anything it checks. The test's `name` stays in the
/// path so tests running in parallel never share a socket. `tests/msg_cli.rs`
/// and `tests/common/mod.rs` put their sockets under `/tmp` for the same reason.
fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from("/tmp").join(format!("viewport-msg-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

fn socket_at(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let listener = UnixListener::bind(path).expect("a socket");
    drop(listener);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("the socket mode");
}

#[test]
fn only_a_private_socket_of_this_user_validates() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = scratch("validation");
    let socket = dir.join("viewport-test.sock");
    socket_at(&socket, 0o600);
    assert!(validate_socket(&socket).is_ok());

    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))
        .expect("a widened mode");
    assert!(validate_socket(&socket).is_err());

    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
        .expect("a restored mode");
    // A symlink is not the thing its target's metadata describes.
    let link = dir.join("link.sock");
    symlink(&socket, &link).expect("a symlink");
    assert!(validate_socket(&link).is_err());

    // Nor is a regular file with the right mode.
    let file = dir.join("file.sock");
    std::fs::write(&file, b"not a socket").expect("a file");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
        .expect("a private mode");
    assert!(validate_socket(&file).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovery_skips_what_it_cannot_safely_connect_to() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = scratch("newest");
    let public = dir.join("viewport-public.sock");
    let private = dir.join("viewport-private.sock");
    socket_at(&public, 0o666);
    // Make sure the private one is later, so "newest" would prefer it even
    // if the public one were eligible.
    std::thread::sleep(Duration::from_millis(20));
    socket_at(&private, 0o600);
    assert_eq!(newest_socket(&dir).as_deref(), Some(private.as_path()));

    // A symlink with a socket's name is a candidate for the skip list,
    // not a way to point discovery at its target.
    let link = dir.join("viewport-link.sock");
    symlink(&private, &link).expect("a symlink");
    std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o600))
        .expect("a mode on the link");
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(newest_socket(&dir).as_deref(), Some(private.as_path()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_peer_of_this_executable_authenticates() {
    // A socket pair's peer is this very process, which is what the
    // compositor end of a real connection looks like to the check: the
    // compositor is this same binary, so both `/proc` links resolve to
    // one path. This is the case `viewport msg` relies on every day.
    let (mine, _theirs) = UnixStream::pair().expect("a socket pair");
    assert!(authenticate_peer(&mine).is_ok());
}

#[test]
fn a_peer_of_another_executable_is_refused() {
    // `sh` stands in for the impostor: same uid, running anything but
    // this executable. A socket pair's `SO_PEERCRED` is captured when the
    // pair is created and can only ever name this process, so the rule is
    // checked against the helper's own pid — which is exactly what a real
    // connection to a socket the helper bound would report. The refusal
    // must name the way out, because the user's only way past the
    // ambiguity is to say which compositor they meant.
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg("sleep 30")
        .spawn()
        .expect("a helper process");
    // `spawn` returns at the fork, not at the exec: on a loaded machine
    // the helper's `/proc/<pid>/exe` can still name this binary for a
    // few milliseconds, and the rule under test is about a peer that is
    // already something else. Wait for the exec before asking.
    let ours = std::fs::read_link("/proc/self/exe").expect("this executable");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && std::fs::read_link(format!("/proc/{}/exe", child.id()))
            .ok()
            .as_deref()
            == Some(ours.as_path())
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let complaint =
        peer_is_this_executable(child.id() as libc::pid_t).expect_err("a foreign executable");
    assert!(complaint.contains("--socket"), "{complaint}");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn a_peer_that_disappeared_is_refused_rather_than_believed() {
    // Verification being impossible is not verification: a helper that is
    // gone before the check leaves no `/proc/<pid>/exe` to read, and an
    // unprovable peer is refused exactly like a disproved one.
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg("true")
        .spawn()
        .expect("a helper process");
    child.wait().expect("the helper exits at once");
    let complaint =
        peer_is_this_executable(child.id() as libc::pid_t).expect_err("an unidentifiable peer");
    assert!(complaint.contains("--socket"), "{complaint}");
}
