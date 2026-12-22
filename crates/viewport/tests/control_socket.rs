// SPDX-License-Identifier: GPL-3.0-or-later
//
// Drives a real compositor over its control socket.
//
// Headless, so this needs no GPU, no display and no seat — which is the whole
// reason the headless backend exists. What it covers is the seam the unit tests
// cannot: that the socket is created with the right permissions, that framing
// and parsing are wired to the handlers, and that a refusal goes back to the
// client that caused it rather than to everyone.

mod common;

use common::{Client, Compositor};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn the_socket_is_private_to_its_owner() {
    use std::os::unix::fs::PermissionsExt;

    let compositor = Compositor::start("perms");
    let mode = std::fs::metadata(&compositor.socket)
        .unwrap()
        .permissions()
        .mode();
    // XDG_RUNTIME_DIR is 0700 and hides it, but the /tmp fallback is not.
    assert_eq!(mode & 0o777, 0o600, "control socket is not 0600");
}

#[test]
fn output_query_answers_with_the_headless_output() {
    let compositor = Compositor::start("output");
    let mut client = compositor.connect();

    client.send(r#"{"type":"output.query"}"#);
    let layout = client.wait_for("output.layout");

    let outputs = layout["outputs"].as_array().expect("outputs array");
    assert_eq!(outputs.len(), 1);
    let output = &outputs[0];
    assert_eq!(output["name"], "HEADLESS-1");
    assert_eq!(output["width"], 1920);
    assert_eq!(output["height"], 1080);
    // Nothing has reserved anything, so the usable area is the whole output.
    assert_eq!(output["usable_width"], 1920);
    assert_eq!(output["usable_height"], 1080);
    // The empty-string convention, never null.
    assert_eq!(output["serial"], "");
    assert!(!output["modes"].as_array().unwrap().is_empty());
}

#[test]
fn mirror_is_one_logical_desktop_with_two_physical_heads() {
    let compositor = Compositor::start("output-mirror");
    let mut client = compositor.connect();
    client.send(r#"{"type":"output.test_add"}"#);
    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","enabled":false}"#);
    client.send(r#"{"type":"output.configure","name":"HEADLESS-2","mirror":"HEADLESS-1"}"#);
    let error = client.wait_for("error");
    assert!(error["message"]
        .as_str()
        .unwrap_or_default()
        .contains("not an enabled logical output"));
    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","enabled":true}"#);
    client.send(
        r#"{"type":"output.configure","name":"HEADLESS-2","mirror":"HEADLESS-1","vrr":"fullscreen"}"#,
    );
    client.send(r#"{"type":"output.query"}"#);

    let mut layout = client.wait_for("output.layout");
    while layout["outputs"].as_array().map(Vec::len) != Some(2)
        || layout["outputs"][1]["role"] != "mirror-sink"
    {
        layout = client.wait_for("output.layout");
    }
    assert_eq!(layout["outputs"][0]["role"], "mirror-source");
    assert_eq!(layout["outputs"][1]["mirror_source"], "HEADLESS-1");
    assert_eq!(layout["outputs"][1]["vrr"], "fullscreen");
    assert_eq!(layout["outputs"][0]["x"], layout["outputs"][1]["x"]);
    assert_eq!(layout["outputs"][0]["width"], layout["outputs"][1]["width"]);

    // A sink's power is not its own while it follows a source: it has no
    // layout rectangle and no `wl_output` global to come back to, so the only
    // way to switch it off is to detach it first. (`apply::output`'s
    // `a_mirror_sinks_power_is_refused_until_the_mirror_is_detached` is the
    // unit guard for the same rule.)
    client.send(r#"{"type":"output.configure","name":"HEADLESS-2","enabled":false}"#);
    let error = client.wait_for("error");
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("detach this mirror"),
        "a sink's power was changed while it still mirrored: {error}"
    );

    // Detached, it is a head of its own again. Switching it off leaves
    // HEADLESS-1 as the only lit screen, whose own power request must be
    // refused rather than leave the desk dark.
    client.send(r#"{"type":"output.configure","name":"HEADLESS-2","mirror":""}"#);
    client.send(r#"{"type":"output.configure","name":"HEADLESS-2","enabled":false}"#);
    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","enabled":false}"#);
    let error = client.wait_for("error");
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("only output"),
        "the last lit screen was switched off: {error}"
    );

    // Back on and re-mirrored for the rest of the test: a disabled sink must
    // not keep the desk lit, and an enabled one is the survivor the removal
    // below promotes.
    client.send(r#"{"type":"output.configure","name":"HEADLESS-2","enabled":true}"#);
    client.send(r#"{"type":"output.configure","name":"HEADLESS-2","mirror":"HEADLESS-1"}"#);

    client.send(r#"{"type":"output.configure","name":"HEADLESS-2","mirror":"HEADLESS-2"}"#);
    let error = client.wait_for("error");
    assert!(error["message"]
        .as_str()
        .unwrap_or_default()
        .contains("itself"));

    client.send(r#"{"type":"output.test_remove","name":"HEADLESS-1"}"#);
    client.send(r#"{"type":"output.query"}"#);
    let mut promoted = client.wait_for("output.layout");
    while promoted["outputs"].as_array().map(Vec::len) != Some(1) {
        promoted = client.wait_for("output.layout");
    }
    assert_eq!(promoted["outputs"][0]["name"], "HEADLESS-2");
    assert_eq!(promoted["outputs"][0]["role"], "desktop");
    assert_eq!(promoted["outputs"][0]["x"], 0);
}

#[test]
fn view_query_answers_with_the_config() {
    let compositor = Compositor::start("config");
    let mut client = compositor.connect();

    client.send(r#"{"type":"view.query"}"#);
    let config = client.wait_for("config");

    assert_eq!(config["layout"], "tiling");
    // Both true, as in src/main.c:69 — "the empty desktop explains itself
    // until told not to". These set no-logo and no-tutorial on the document
    // when false, and on a desktop with no windows they are the only things
    // there are to draw, so getting them wrong leaves bare wallpaper and
    // looks like a compositor that is not drawing the shell at all.
    //
    // Asserting is_boolean() here is what let that through.
    assert_eq!(config["logo"], true, "the empty desktop would be bare");
    assert_eq!(config["tutorial"], true, "the empty desktop would be bare");
    // Unset members are omitted, not null.
    assert!(config.get("bar").is_none());
    assert!(config.get("rules").is_none());
    // Always present, like `dark_mode`: the compositor has an answer even when
    // the file says nothing, and absent here is the glass the bar has always
    // been.
    assert_eq!(config["bar_blur"], true);
}

#[test]
fn a_config_file_reaches_the_shell() {
    // The point of the file: what it says is what the shell is told on
    // connect. Anything the file leaves out keeps its built-in value, which is
    // why "tutorial" is still true here.
    let dir = std::env::temp_dir().join("viewport-config-integration");
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    let path = dir.join("viewport/config.json");
    std::fs::write(
        &path,
        r#"{"layout":"scrolling","logo":false,"bar":"auto","bar_blur":false}"#,
    )
    .expect("write");

    let compositor = Compositor::builder("config-file")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    client.send(r#"{"type":"view.query"}"#);
    let config = client.wait_for("config");

    assert_eq!(config["layout"], "scrolling");
    assert_eq!(config["logo"], false);
    assert_eq!(config["bar"], "auto");
    assert_eq!(config["bar_blur"], false);
    // Not in the file, so still the built-in.
    assert_eq!(config["tutorial"], true);

    let _ = std::fs::remove_file(&path);
}

/// The colour scheme, both ways: the shell has to be able to read it before it
/// can draw a switch for it.
///
/// It was set-only — `appearance toggle` on a chord and nothing in the `config`
/// event — so a settings panel could move the setting and had no way to show
/// where it was. A switch drawn from a guess is one that shows the wrong state
/// until somebody presses it twice.
#[test]
fn the_colour_scheme_is_announced_as_well_as_set() {
    let compositor = Compositor::start("dark-mode");
    let mut client = compositor.connect();

    client.send(r#"{"type":"view.query"}"#);
    // Dark unless something says otherwise, which is what the session starts
    // on and what `docs/configuration.md` says absence means.
    assert_eq!(client.wait_for("config")["dark_mode"], true);

    // A panel sends the state it wants rather than a toggle, so that two
    // clicks on a switch do not depend on which value the desk was on.
    client.send(r#"{"type":"config.dark_mode","enabled":false}"#);
    assert_eq!(client.wait_for("config")["dark_mode"], false);
    client.send(r#"{"type":"config.dark_mode","enabled":false}"#);
    assert_eq!(client.wait_for("config")["dark_mode"], false);

    // And absent toggles, which is what the keybinding wants.
    client.send(r#"{"type":"config.dark_mode"}"#);
    assert_eq!(client.wait_for("config")["dark_mode"], true);
}

/// The hide trio, both ways: the shell has to be able to read it before it
/// can draw a switch for it, and the toggle has to land on the deadline the
/// compositor arms — off to 2000, 2000 to off.
#[test]
fn the_cursor_hide_deadline_is_announced_as_well_as_set() {
    let compositor = Compositor::start("cursor-hide");
    let mut client = compositor.connect();

    client.send(r#"{"type":"view.query"}"#);
    // Absent from the file means the compositor keeps whatever it had — off.
    assert!(client.wait_for("config")["cursor"].is_null());

    // A panel sends the state it wants.
    client.send(r#"{"type":"config.cursor","hide_after_ms":1500}"#);
    assert_eq!(
        client.wait_for("config")["cursor"]["hide_after_ms"],
        1500,
        "the setter stayed silent"
    );
    client.send(r#"{"type":"config.cursor","hide_after_ms":0,"hide_on_key_press":true}"#);
    let config = client.wait_for("config");
    assert_eq!(config["cursor"]["hide_after_ms"], 0);
    assert_eq!(config["cursor"]["hide_on_key_press"], true);

    // Zero is off: the next deadline is gone, so a timer armed earlier fires
    // into nothing. The bare toggle brings the deadline back at the default.
    client.send(r#"{"type":"config.cursor"}"#);
    assert_eq!(
        client.wait_for("config")["cursor"]["hide_after_ms"],
        2000,
        "absent did not toggle off back on"
    );

    // A negative deadline is refused whole: the prior value stands.
    client.send(r#"{"type":"config.cursor","hide_after_ms":-50}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.cursor"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["cursor"]["hide_after_ms"],
        2000,
        "the refused half got applied anyway"
    );

    // The rest of the cursor block arrives the same way: only the fields
    // given change.
    client.send(
        r#"{"type":"config.cursor","size":24,"follow_mouse":true,"follow_mouse_threshold":1.5,"follow_mouse_shrink":4}"#,
    );
    let config = client.wait_for("config");
    assert_eq!(config["cursor"]["size"], 24);
    assert_eq!(config["cursor"]["follow_mouse"], true);
    assert_eq!(config["cursor"]["follow_mouse_threshold"], 1.5);
    assert_eq!(config["cursor"]["follow_mouse_shrink"], 4.0);
    assert_eq!(config["cursor"]["hide_after_ms"], 2000);

    // The shrink is refused negative like the threshold is: an inset that
    // grows the box defeats the whole feature, and the prior value stands.
    client.send(r#"{"type":"config.cursor","follow_mouse_shrink":-2}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("follow_mouse_shrink"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["cursor"]["follow_mouse_shrink"],
        4.0,
        "the refused half got applied anyway"
    );

    // And a message that names only another field no longer toggles.
    client.send(r#"{"type":"config.cursor","hide_after_ms":3000}"#);
    assert_eq!(
        client.wait_for("config")["cursor"]["hide_after_ms"],
        3000,
        "setting the deadline twice landed on the toggle"
    );
}

#[test]
fn the_cursor_warp_policy_is_set_and_announced() {
    let compositor = Compositor::start("cursor-warp");
    let mut client = compositor.connect();

    // Absent is off: nothing names a warp, so the pointer stays where it was
    // on a switch, as it always has.
    client.send(r#"{"type":"view.query"}"#);
    let cursor = client.wait_for("config")["cursor"].clone();
    assert!(cursor["no_warps"].is_null());
    assert!(cursor["warp_on_change_workspace"].is_null());

    // Both fields land and ride back in the config event. Naming them is not
    // a bare message, so the hide deadline is left alone rather than toggled.
    client.send(r#"{"type":"config.cursor","no_warps":true,"warp_on_change_workspace":1}"#);
    let config = client.wait_for("config");
    assert_eq!(config["cursor"]["no_warps"], true);
    assert_eq!(config["cursor"]["warp_on_change_workspace"], 1);
    assert!(
        config["cursor"]["hide_after_ms"].is_null(),
        "naming the warp fields toggled the hide deadline"
    );

    // Mode 2 forces past no_warps; naming it alone leaves no_warps standing.
    client.send(r#"{"type":"config.cursor","warp_on_change_workspace":2}"#);
    let config = client.wait_for("config");
    assert_eq!(config["cursor"]["warp_on_change_workspace"], 2);
    assert_eq!(config["cursor"]["no_warps"], true);

    // Above 2 names no behaviour and is refused whole: the prior value stands.
    client.send(r#"{"type":"config.cursor","warp_on_change_workspace":3}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("warp_on_change_workspace"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["cursor"]["warp_on_change_workspace"],
        2,
        "the refused value got applied anyway"
    );
}

#[test]
fn the_shell_animation_pace_is_set_and_announced() {
    let compositor = Compositor::start("motion");
    let mut client = compositor.connect();

    client.send(r#"{"type":"view.query"}"#);
    assert!(client.wait_for("config")["motion"].is_null());

    client.send(r#"{"type":"config.motion","duration":120.0,"ease":"linear"}"#);
    let config = client.wait_for("config");
    assert_eq!(config["motion"]["duration"], 120.0);
    assert_eq!(config["motion"]["ease"], "linear");
    assert!(config["motion"]["enabled"].is_null());
    assert!(config["motion"]["slow"].is_null());

    // Only the fields given change, so a switch that only speaks of on/off
    // leaves the pace alone.
    client.send(r#"{"type":"config.motion","enabled":false}"#);
    let config = client.wait_for("config");
    assert_eq!(config["motion"]["enabled"], false);
    assert_eq!(config["motion"]["duration"], 120.0);

    // A negative pace is refused whole: the prior value stands.
    client.send(r#"{"type":"config.motion","duration":-1.0}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.motion"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["motion"]["duration"],
        120.0,
        "the refused half got applied anyway"
    );
}

/// The idle deadlines, the lid policy, the keymap, the per-device input, the
/// notification sound and history, and the magnifier: each has new machinery
/// behind its setter, so each is set, read back off the `config` event, and
/// refused whole on an invalid value.
#[test]
fn config_setters_with_machinery_land_and_read_back() {
    let compositor = Compositor::start("config-machinery");
    let mut client = compositor.connect();

    client.send(r#"{"type":"view.query"}"#);
    let config = client.wait_for("config");
    // Nothing in the file means the compositor keeps whatever it had — off.
    assert!(config["idle"].is_null());
    assert!(config["lid"].is_null());
    assert!(config["keyboard"].is_null());
    assert!(config["input"].is_null());
    // The magnifier always has an answer once it is configured, which every
    // load does — the shipped step and ceiling.
    assert_eq!(config["magnify"]["step"], 0.5);
    assert_eq!(config["magnify"]["max"], 8.0);

    // The idle deadlines and the locker.
    client.send(
        r#"{"type":"config.idle","lock_after":600,"lock_delay":10,"lock_command":"swaylock"}"#,
    );
    let config = client.wait_for("config");
    assert_eq!(config["idle"]["lock_after"], 600);
    assert_eq!(config["idle"]["lock_delay"], 10);
    assert_eq!(config["idle"]["lock_command"], "swaylock");
    assert!(config["idle"]["blank_after"].is_null());

    // Only the fields given change.
    client.send(r#"{"type":"config.idle","blank_after":300}"#);
    let config = client.wait_for("config");
    assert_eq!(config["idle"]["blank_after"], 300);
    assert_eq!(config["idle"]["lock_after"], 600);

    // A negative deadline is refused whole: the prior value stands.
    client.send(r#"{"type":"config.idle","lock_after":-1}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.idle"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["idle"]["lock_after"],
        600,
        "the refused half got applied anyway"
    );

    // The lid policy, on the same terms.
    client.send(r#"{"type":"config.lid","action":"lock"}"#);
    assert_eq!(client.wait_for("config")["lid"], "lock");
    client.send(r#"{"type":"config.lid","action":"nap"}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.lid"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["lid"],
        "lock",
        "an unknown action replaced the policy"
    );

    // The keymap is recompiled over the socket.
    client.send(r#"{"type":"config.keyboard","layout":"de","repeat_rate":30}"#);
    let config = client.wait_for("config");
    assert_eq!(config["keyboard"]["layout"], "de");
    assert_eq!(config["keyboard"]["repeat_rate"], 30);
    assert!(config["keyboard"]["variant"].is_null());

    // Only the fields given change, and a repeat of zero is refused whole.
    client.send(r#"{"type":"config.keyboard","repeat_rate":0}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.keyboard"));
    client.send(r#"{"type":"view.query"}"#);
    let config = client.wait_for("config");
    assert_eq!(
        config["keyboard"]["repeat_rate"], 30,
        "the refused half got applied anyway"
    );
    assert_eq!(config["keyboard"]["layout"], "de");

    // A keymap xkb refuses leaves the old one standing and is rejected.
    client.send(r#"{"type":"config.keyboard","layout":"no-such-layout"}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.keyboard"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["keyboard"]["layout"],
        "de",
        "a refused keymap was recorded anyway"
    );

    // Per-device input, named the way the file names it.
    client.send(r#"{"type":"config.input","device":"*","tap":true,"scroll_factor":2.0}"#);
    let config = client.wait_for("config");
    assert_eq!(config["input"]["*"]["tap"], true);
    assert_eq!(config["input"]["*"]["scroll_factor"], 2.0);

    // An entry that does not exist yet is created; its neighbour stands.
    client
        .send(r#"{"type":"config.input","device":"046d:c52b:USB Receiver","natural_scroll":true}"#);
    let config = client.wait_for("config");
    assert_eq!(
        config["input"]["046d:c52b:USB Receiver"]["natural_scroll"],
        true
    );
    assert_eq!(config["input"]["*"]["tap"], true);

    // An unknown profile and an unnamed device are refused whole.
    client.send(r#"{"type":"config.input","device":"*","accel_profile":"bogus"}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.input"));
    client.send(r#"{"type":"config.input","tap":true}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.input"));
    client.send(r#"{"type":"view.query"}"#);
    let config = client.wait_for("config");
    assert!(
        config["input"]["*"]["accel_profile"].is_null(),
        "the refused half got applied anyway"
    );

    // The notification sound and how many the centre keeps.
    client.send(r#"{"type":"config.notifications","sound_file":"/sounds/notify.ogg","history":5}"#);
    let config = client.wait_for("config");
    assert_eq!(config["notifications"]["sound_file"], "/sounds/notify.ogg");
    assert_eq!(config["notifications"]["history"], 5);

    // The magnifier's step and ceiling, clamped to what it can do.
    client.send(r#"{"type":"config.magnify","step":0.25,"max":6.0}"#);
    let config = client.wait_for("config");
    assert_eq!(config["magnify"]["step"], 0.25);
    assert_eq!(config["magnify"]["max"], 6.0);

    client.send(r#"{"type":"config.magnify","max":100.0}"#);
    assert_eq!(
        client.wait_for("config")["magnify"]["max"],
        32.0,
        "the event must carry the ceiling, not the ask"
    );

    // A step that is not a positive number is refused whole.
    client.send(r#"{"type":"config.magnify","step":-1.0}"#);
    let error = client.wait_for("error");
    assert!(error.to_string().contains("config.magnify"));
    client.send(r#"{"type":"view.query"}"#);
    assert_eq!(
        client.wait_for("config")["magnify"]["step"],
        0.25,
        "the refused half got applied anyway"
    );
}

#[test]
fn unknown_names_over_the_socket_are_refused_not_warned() {
    let compositor = Compositor::start("config-refusals");
    let mut client = compositor.connect();

    // These all warn-and-keep on the file path, which is right for a file a
    // person wrote. Over the socket they are refused, which is what a tool
    // that reported them needs.
    client.send(r#"{"type":"config.tiling_mode","mode":"diagonal"}"#);
    assert!(client
        .wait_for("error")
        .to_string()
        .contains("config.tiling_mode"));
    client.send(r#"{"type":"config.layout","layout":"nope"}"#);
    assert!(client
        .wait_for("error")
        .to_string()
        .contains("config.layout"));
    client.send(r#"{"type":"config.osk","mode":"whenever"}"#);
    assert!(client.wait_for("error").to_string().contains("config.osk"));

    client.send(r#"{"type":"view.query"}"#);
    let config = client.wait_for("config");
    assert!(config["layout"] == "tiling");
    assert!(config["tiling_mode"].is_null());
    assert_eq!(config["osk"], "auto");
}

#[cfg(unix)]
type OverlayStamp = (u64, Option<std::time::SystemTime>);
#[cfg(not(unix))]
type OverlayStamp = Option<std::time::SystemTime>;

fn overlay_stamp(path: &std::path::Path) -> Option<OverlayStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some((meta.ino(), modified))
    }
    #[cfg(not(unix))]
    {
        Some(modified)
    }
}

/// Issue `config.save`, wait for `config.saved`, and wait until the deferred
/// atomic rename actually replaces `path` on disk.
///
/// Checking the file stamp (inode + mtime on Unix) rather than file existence
/// guarantees subsequent saves and identical-content saves are observed too,
/// and prevents `Compositor::drop` (SIGKILL) from cutting off the writer.
fn save_and_wait_for_overlay(client: &mut Client, path: &std::path::Path) -> serde_json::Value {
    let before = overlay_stamp(path);
    client.send(r#"{"type":"config.save"}"#);
    let saved = client.wait_for("config.saved");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(after) = overlay_stamp(path) {
            if Some(after) != before {
                return saved;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for deferred settings save to land at {}",
        path.display()
    );
}

/// The whole of the persistence answer, end to end: set something at runtime,
/// save, restart, and find it still there.
///
/// This is the property the settings panel is built on and the one nothing
/// else in the tree checks — the runtime setters deliberately do not touch the
/// disk, so before `config.save` existed the answer to "does a change stick"
/// was no. The overlay goes *beside* the config file rather than into it; the
/// config file here has a value of its own for one of the same keys, and the
/// overlay has to win.
#[test]
fn saved_settings_come_back_after_a_restart() {
    let dir = std::env::temp_dir().join("viewport-settings-integration");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    let config = dir.join("viewport/config.json");
    let overlay = dir.join("viewport/settings.json");
    std::fs::write(&config, r#"{"gaps":{"inner":3},"dark_mode":true}"#).expect("write");

    {
        let compositor = Compositor::builder("settings-save")
            .env("XDG_CONFIG_HOME", &dir)
            .start();
        let mut client = compositor.connect();

        client.send(r#"{"type":"config.gaps","inner":21,"outer":7}"#);
        client.send(r#"{"type":"config.dark_mode","enabled":false}"#);
        let saved = save_and_wait_for_overlay(&mut client, &overlay);
        assert_eq!(saved["path"], overlay.to_string_lossy().as_ref());
    }

    // Written, and written as the config file's own vocabulary — this is the
    // check that stops the overlay from drifting into a private format the
    // reader would silently ignore every key of.
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read the overlay"))
            .expect("the overlay is JSON");
    assert_eq!(written["gaps"]["inner"], 21);
    assert_eq!(written["gaps"]["outer"], 7);
    assert_eq!(written["dark_mode"], false);
    // Nothing configured a monitor, so nothing was saved about one. Saving
    // every head would freeze whatever mode the backend picked for a screen
    // nobody has an opinion about.
    assert!(written.get("outputs").is_none());

    // And the config file is untouched, comments, formatting and all — the
    // entire argument for the overlay existing.
    assert_eq!(
        std::fs::read_to_string(&config).expect("read the config"),
        r#"{"gaps":{"inner":3},"dark_mode":true}"#
    );

    {
        let compositor = Compositor::builder("settings-restart")
            .env("XDG_CONFIG_HOME", &dir)
            .start();
        let mut client = compositor.connect();
        client.send(r#"{"type":"view.query"}"#);
        let config_event = client.wait_for("config");
        assert_eq!(
            config_event["gaps"]["inner"], 21,
            "the overlay lost to the file"
        );
        assert_eq!(config_event["gaps"]["outer"], 7);
        assert_eq!(config_event["dark_mode"], false);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Saving writes only the settings touched at runtime (plus any keys carried
/// over from a prior `settings.json`), never untouched keys from `config.json`.
///
/// On declarative setups (such as NixOS / Home Manager where `config.json` is a
/// symlink into `/nix/store`), dumping every field from `config.json` into
/// `settings.json` froze resolved `/nix/store/...` paths and shadowed every
/// future rebuild of `config.json`.
#[cfg(unix)]
#[test]
fn saving_only_writes_touched_settings_and_preserves_prior_overlay() {
    use std::os::unix::fs::symlink;

    let dir = std::env::temp_dir().join("viewport-settings-minimal-diff");
    let _ = std::fs::remove_dir_all(&dir);
    let store = dir.join("store");
    let cfg_dir = dir.join("viewport");
    std::fs::create_dir_all(&store).expect("mkdir store");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir viewport");

    let store_config = store.join("config.json");
    let config_link = cfg_dir.join("config.json");
    let overlay = cfg_dir.join("settings.json");

    let initial_config =
        r#"{"gaps":{"inner":3},"border":{"width":2},"layout":"scrolling","dark_mode":true}"#;
    std::fs::write(&store_config, initial_config).expect("write store config");
    symlink(&store_config, &config_link).expect("symlink config.json");

    // Session 1: change ONLY gaps and save.
    {
        let compositor = Compositor::builder("settings-minimal-s1")
            .env("XDG_CONFIG_HOME", &dir)
            .start();
        let mut client = compositor.connect();

        client.send(r#"{"type":"config.gaps","inner":21}"#);
        let saved = save_and_wait_for_overlay(&mut client, &overlay);
        assert_eq!(saved["path"], overlay.to_string_lossy().as_ref());
    }

    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read overlay"))
            .expect("valid JSON");
    assert_eq!(written["gaps"]["inner"], 21);
    let keys: Vec<&str> = written
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        vec!["gaps"],
        "only the touched setting may be written to settings.json"
    );
    // Symlinked config.json and its target are untouched.
    assert!(std::fs::symlink_metadata(&config_link)
        .expect("config link")
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read_to_string(&store_config).expect("store config"),
        initial_config
    );

    // Simulate rebuilding declarative config.json: change untouched border.width 2 -> 5.
    let updated_config =
        r#"{"gaps":{"inner":3},"border":{"width":5},"layout":"scrolling","dark_mode":true}"#;
    std::fs::write(&store_config, updated_config).expect("update store config");

    // Session 2: updated border.width shines through, saved gaps stay, and
    // saving a second setting (dark_mode) preserves gaps without copying border.
    {
        let compositor = Compositor::builder("settings-minimal-s2")
            .env("XDG_CONFIG_HOME", &dir)
            .start();
        let mut client = compositor.connect();
        client.send(r#"{"type":"view.query"}"#);
        let config_event = client.wait_for("config");
        assert_eq!(config_event["gaps"]["inner"], 21);
        assert_eq!(
            config_event["border"]["width"], 5,
            "untouched config.json changes must not be shadowed by settings.json"
        );

        client.send(r#"{"type":"config.dark_mode","enabled":false}"#);
        let _ = save_and_wait_for_overlay(&mut client, &overlay);
    }

    let written2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read overlay 2"))
            .expect("valid JSON");
    let mut keys2: Vec<&str> = written2
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    keys2.sort_unstable();
    assert_eq!(
        keys2,
        vec!["dark_mode", "gaps"],
        "second save must preserve prior overlay keys and omit untouched config keys"
    );
    assert_eq!(written2["gaps"]["inner"], 21);
    assert_eq!(written2["dark_mode"], false);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Saving must refuse to replace a symlinked `settings.json`.
#[cfg(unix)]
#[test]
fn saving_refuses_to_overwrite_symlinked_settings_json() {
    use std::os::unix::fs::symlink;

    let dir = std::env::temp_dir().join("viewport-settings-symlink-refuse");
    let _ = std::fs::remove_dir_all(&dir);
    let store = dir.join("store");
    let cfg_dir = dir.join("viewport");
    std::fs::create_dir_all(&store).expect("mkdir store");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir viewport");

    std::fs::write(cfg_dir.join("config.json"), r#"{"gaps":{"inner":3}}"#).expect("config");
    let store_settings = store.join("settings.json");
    std::fs::write(&store_settings, "{}\n").expect("store settings");
    let settings_link = cfg_dir.join("settings.json");
    symlink(&store_settings, &settings_link).expect("symlink settings.json");

    {
        let compositor = Compositor::builder("settings-symlink-refuse")
            .env("XDG_CONFIG_HOME", &dir)
            .start();
        let mut client = compositor.connect();

        client.send(r#"{"type":"config.gaps","inner":21}"#);
        client.send(r#"{"type":"config.save"}"#);
        let err = client.wait_for("error");
        assert_eq!(err["context"], "config.save");
        assert!(
            err["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("symbolic link")),
            "expected symbolic link refusal, got {err}"
        );
    }

    assert!(
        std::fs::symlink_metadata(&settings_link)
            .expect("settings link")
            .file_type()
            .is_symlink(),
        "settings.json symlink must not be replaced"
    );
    assert_eq!(
        std::fs::read_to_string(&store_settings).expect("store settings intact"),
        "{}\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Saving after unplugging a confirmed monitor — or after restarting with a
/// disconnected monitor already in `settings.json` — must preserve that
/// monitor's entry in `settings.json`.
#[test]
fn saving_preserves_unplugged_confirmed_outputs_and_prior_startup_outputs() {
    let dir = std::env::temp_dir().join("viewport-settings-unplugged-outputs");
    let _ = std::fs::remove_dir_all(&dir);
    let cfg_dir = dir.join("viewport");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir viewport");
    std::fs::write(cfg_dir.join("config.json"), "{}").expect("write config.json");
    let overlay_path = cfg_dir.join("settings.json");

    {
        let compositor = Compositor::builder("settings-unplugged-s1")
            .env("XDG_CONFIG_HOME", &dir)
            .start();
        let mut client = compositor.connect();

        client.send(r#"{"type":"output.test_add"}"#);
        let added = client.wait_for("output.layout");
        assert_eq!(added["outputs"].as_array().map(Vec::len), Some(2));

        client.send(r#"{"type":"output.configure","name":"HEADLESS-2","scale":2.0}"#);
        client.send(r#"{"type":"output.confirm"}"#);
        let _ = save_and_wait_for_overlay(&mut client, &overlay_path);

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&overlay_path).expect("read overlay 1"))
                .expect("valid JSON");
        assert_eq!(written["outputs"]["HEADLESS-2"]["scale"], 2.0);

        client.send(r#"{"type":"output.test_remove","name":"HEADLESS-2"}"#);
        let removed = client.wait_for("output.layout");
        assert_eq!(removed["outputs"].as_array().map(Vec::len), Some(1));

        client.send(r#"{"type":"config.dark_mode","enabled":false}"#);
        let _ = save_and_wait_for_overlay(&mut client, &overlay_path);
    }

    let mut written_after_unplug: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay_path).expect("read overlay 2"))
            .expect("valid JSON");
    assert_eq!(written_after_unplug["dark_mode"], false);
    assert_eq!(
        written_after_unplug["outputs"]["HEADLESS-2"]["scale"], 2.0,
        "saving after unplugging HEADLESS-2 must preserve its confirmed entry"
    );

    // Also verify across restart when settings.json starts with an unplugged
    // external monitor like HDMI-A-9.
    written_after_unplug["outputs"]["HDMI-A-9"] = serde_json::json!({
        "enabled": true,
        "scale": 1.5
    });
    std::fs::write(
        &overlay_path,
        serde_json::to_string_pretty(&written_after_unplug).expect("serialize overlay"),
    )
    .expect("write overlay with HDMI-A-9");

    {
        let compositor = Compositor::builder("settings-unplugged-s2")
            .env("XDG_CONFIG_HOME", &dir)
            .start();
        let mut client = compositor.connect();

        client.send(r#"{"type":"config.gaps","inner":12}"#);
        let _ = save_and_wait_for_overlay(&mut client, &overlay_path);
    }

    let written_after_restart: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay_path).expect("read overlay 3"))
            .expect("valid JSON");
    assert_eq!(written_after_restart["gaps"]["inner"], 12);
    assert_eq!(written_after_restart["dark_mode"], false);
    assert_eq!(
        written_after_restart["outputs"]["HEADLESS-2"]["scale"], 2.0,
        "restart save must preserve HEADLESS-2"
    );
    assert_eq!(
        written_after_restart["outputs"]["HDMI-A-9"]["scale"], 1.5,
        "restart save must preserve disconnected HDMI-A-9"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Reverting an unconfirmed change on a previously untouched monitor must not
/// leave it marked as touched, and saving during a new unconfirmed change on
/// an already-confirmed monitor must preserve the prior confirmed entry.
#[test]
fn saving_during_unconfirmed_or_reverted_output_change_does_not_leak_or_wipe() {
    let dir = std::env::temp_dir().join("viewport-settings-revert-outputs");
    let _ = std::fs::remove_dir_all(&dir);
    let cfg_dir = dir.join("viewport");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir viewport");
    std::fs::write(cfg_dir.join("config.json"), "{}").expect("write config.json");
    let overlay_path = cfg_dir.join("settings.json");

    let compositor = Compositor::builder("settings-revert-outputs")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();

    // 1. Untouched monitor -> risky change -> output.revert -> config.save
    // must NOT write HEADLESS-1 into settings.json.
    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","scale":2.0}"#);
    client.send(r#"{"type":"output.query"}"#);
    let mut applied = client.wait_for("output.layout");
    while applied["outputs"][0]["scale"].as_f64() != Some(2.0) {
        applied = client.wait_for("output.layout");
    }

    client.send(r#"{"type":"output.revert"}"#);
    client.send(r#"{"type":"output.query"}"#);
    let mut reverted = client.wait_for("output.layout");
    while reverted["outputs"][0]["scale"].as_f64() != Some(1.0) {
        reverted = client.wait_for("output.layout");
    }

    client.send(r#"{"type":"config.gaps","inner":14}"#);
    let _ = save_and_wait_for_overlay(&mut client, &overlay_path);

    let written1: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay_path).expect("read overlay 1"))
            .expect("valid JSON");
    assert_eq!(written1["gaps"]["inner"], 14);
    assert!(
        written1.get("outputs").is_none(),
        "reverted untouched monitor must not be written to settings.json: {written1}"
    );

    // 2. Confirmed monitor -> new unconfirmed change -> config.save during
    // countdown must preserve the prior confirmed value (1.5), neither wiping
    // it nor saving the unconfirmed value (2.0).
    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","scale":1.5}"#);
    client.send(r#"{"type":"output.confirm"}"#);
    let _ = save_and_wait_for_overlay(&mut client, &overlay_path);

    let written2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay_path).expect("read overlay 2"))
            .expect("valid JSON");
    assert_eq!(written2["outputs"]["HEADLESS-1"]["scale"], 1.5);

    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","scale":2.0}"#);
    client.send(r#"{"type":"output.query"}"#);
    let mut unconfirmed = client.wait_for("output.layout");
    while unconfirmed["outputs"][0]["scale"].as_f64() != Some(2.0) {
        unconfirmed = client.wait_for("output.layout");
    }

    client.send(r#"{"type":"config.dark_mode","enabled":false}"#);
    let _ = save_and_wait_for_overlay(&mut client, &overlay_path);

    let written3: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay_path).expect("read overlay 3"))
            .expect("valid JSON");
    assert_eq!(written3["dark_mode"], false);
    assert_eq!(
        written3["outputs"]["HEADLESS-1"]["scale"], 1.5,
        "saving during unconfirmed change must keep prior confirmed scale 1.5"
    );

    client.send(r#"{"type":"output.revert"}"#);
    client.send(r#"{"type":"output.query"}"#);
    let mut back_to_confirmed = client.wait_for("output.layout");
    while back_to_confirmed["outputs"][0]["scale"].as_f64() != Some(1.5) {
        back_to_confirmed = client.wait_for("output.layout");
    }

    let _ = save_and_wait_for_overlay(&mut client, &overlay_path);

    let written4: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay_path).expect("read overlay 4"))
            .expect("valid JSON");
    assert_eq!(
        written4["outputs"]["HEADLESS-1"]["scale"], 1.5,
        "reverting back to confirmed monitor state must keep scale 1.5"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A monitor change is provisional until somebody says they can see it.
///
/// `docs/ipc.md` has described this countdown since before anything armed one:
/// `output.confirm` was a handler with an empty body. Anything that read the
/// documentation and skipped the confirmation therefore kept a mode that had
/// blanked the screen, which is the exact failure the sentence rules out.
///
/// Driven with `output.revert` rather than by waiting out the twelve seconds —
/// the deadline is the same code path, and a test that sleeps for twelve
/// seconds to prove it is a test nobody runs.
#[test]
fn an_output_change_can_be_taken_back() {
    let compositor = Compositor::start("output-revert");
    let mut client = compositor.connect();

    client.send(r#"{"type":"output.query"}"#);
    let before = client.wait_for("output.layout")["outputs"][0]["scale"]
        .as_f64()
        .expect("a scale");
    assert_eq!(before, 1.0);

    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","scale":2.0}"#);
    client.send(r#"{"type":"output.query"}"#);
    // Two layouts go out — the configure's own and the query's — and both say
    // the same thing, so reading either is reading the change.
    let mut applied = client.wait_for("output.layout");
    while applied["outputs"][0]["scale"].as_f64() != Some(2.0) {
        applied = client.wait_for("output.layout");
    }

    client.send(r#"{"type":"output.revert"}"#);
    client.send(r#"{"type":"output.query"}"#);
    let mut back = client.wait_for("output.layout");
    while back["outputs"][0]["scale"].as_f64() != Some(1.0) {
        back = client.wait_for("output.layout");
    }
    assert_eq!(back["outputs"][0]["scale"], 1.0);
}

/// And a confirmed one stays.
///
/// The other half, and the one worth a test of its own: a revert that fires
/// after the confirmation would undo a change somebody explicitly kept, which
/// is worse than never having offered the countdown.
#[test]
fn a_confirmed_output_change_is_not_taken_back() {
    let compositor = Compositor::start("output-confirm");
    let mut client = compositor.connect();

    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","scale":2.0}"#);
    client.send(r#"{"type":"output.confirm"}"#);
    // A revert after the confirmation has nothing to go back to, and says so
    // by doing nothing rather than by refusing — the deadline may have fired a
    // moment before the click, and the desk is then in the state the click
    // asked for.
    client.send(r#"{"type":"output.revert"}"#);
    client.send(r#"{"type":"output.query"}"#);

    let mut layout = client.wait_for("output.layout");
    while layout["outputs"][0]["scale"].as_f64() != Some(2.0) {
        layout = client.wait_for("output.layout");
    }
    assert_eq!(layout["outputs"][0]["scale"], 2.0);
}

/// A real layer-shell client, run against a real compositor.
///
/// wmenu is the reason layer-shell was ported and it exercises the whole path:
/// the global has to exist, the surface has to be arranged, and the initial
/// configure has to carry a width — it asks for zero, meaning "the compositor
/// decides", and allocates a buffer from whatever it is told. Every one of
/// those was wrong at some point and each failed differently: no global was an
/// assertion inside wmenu, no configure was an invalid shm pool.
#[test]
fn a_layer_shell_client_is_configured_with_a_real_size() {
    use std::io::Read;

    let compositor = Compositor::start("layer");
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");

    let mut child = match Command::new("wmenu")
        .env("WAYLAND_DISPLAY", &display)
        .env("WAYLAND_DEBUG", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        // Not installed. Skipping is right; failing would make the suite
        // depend on what happens to be on the machine.
        Err(_) => return,
    };
    use std::io::Write as _;
    let _ = child.stdin.take().unwrap().write_all(b"alpha\n");

    std::thread::sleep(Duration::from_secs(2));
    let _ = child.kill();
    let mut trace = String::new();
    let _ = child.stderr.take().unwrap().read_to_string(&mut trace);
    let _ = child.wait();
    // libwayland colours its trace, and it does not ask whether anything is
    // watching: the request name and its arguments come out with an escape
    // between them, so `.configure(` never appears literally and this test
    // failed on a compositor that was answering perfectly. Stripped rather
    // than matched around, because every future assertion here would have to
    // remember.
    let trace = strip_ansi(&trace);

    assert!(
        trace.contains("zwlr_layer_surface_v1"),
        "wmenu never got a layer surface: {trace}"
    );
    // The width it was told, not the zero it asked for.
    let configured = trace
        .lines()
        .find(|line| line.contains("zwlr_layer_surface_v1") && line.contains(".configure("));
    let configured = configured.unwrap_or_else(|| panic!("no configure in: {trace}"));
    assert!(
        configured.contains(", 1920, "),
        "configured with no width, so the client allocates nothing: {configured}"
    );
    assert!(
        !trace.contains("invalid wl_shm_pool size"),
        "the client was configured into an impossible buffer: {trace}"
    );
}

/// A window still gets a rectangle when nothing answers view.added.
///
/// The whole layout lives in a web page, so a shell that throws, fails to load
/// or is served from a machine that has gone away places nothing — and a
/// window that is never placed is never shown. Without this the session is a
/// black screen with a working keyboard and no way to find out why.
#[test]
fn an_unanswered_window_is_laid_out_anyway() {
    // `no_shell()` is what makes the next line true on every machine: the
    // compositor starts its shell unasked, and a shell binary beside the
    // test compositor (another crate's, left by an earlier full build) would
    // answer `view.added` itself — correctly, and with a layout of its own —
    // leaving the watchdog stood down and this test measuring the shell
    // instead of the rescue. See `Builder::no_shell`.
    let compositor = Compositor::builder("watchdog").no_shell().start();
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");

    // A client, and deliberately no shell: nothing will answer view.added.
    let mut client = compositor.connect();
    let mut child = match Command::new("foot")
        .env("WAYLAND_DISPLAY", &display)
        .arg("-c")
        .arg("/dev/null")
        .arg("-e")
        .arg("sleep")
        .arg("30")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        // Not installed; the assertion would test nothing.
        Err(_) => return,
    };

    let added = client.wait_for("view.added");
    let id = added["id"].as_u64().expect("an id");

    // Nothing places it, so the watchdog has to. Its deadline is 2500ms.
    std::thread::sleep(Duration::from_millis(4000));
    client.send(r#"{"type":"view.query"}"#);

    // The replay carries the geometry the compositor settled on.
    let mut placed = None;
    for _ in 0..64 {
        let message = client.wait_for("view.added");
        if message["id"].as_u64() == Some(id) && message["replay"] == true {
            placed = Some(message);
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();

    let placed = placed.expect("the window was never replayed");
    // The headless output is 1920x1080 and this is the only window, so the
    // fallback gives it the whole thing.
    assert_eq!(
        placed["width"], 1920,
        "the watchdog did not lay the window out: {placed}"
    );
}

/// The bar's numbers arrive without anyone asking.
///
/// The shell cannot read /proc — it is a page loaded from file:// — so a bar
/// with no compositor sampling behind it shows nothing at all.
#[test]
fn status_updates_arrive_on_their_own() {
    let compositor = Compositor::start("status");
    let mut client = compositor.connect();

    // Unprompted: this is a broadcast on a timer, not a reply.
    let status = client.wait_for("status.update");

    // -1 means "could not read", which is what the bar tests for. On a Linux
    // machine running this test, /proc is there.
    let memory = status["memory"].as_f64().expect("memory is a number");
    assert!(
        (0.0..=100.0).contains(&memory),
        "memory should be a percentage, got {memory}"
    );
    assert!(
        status["disk_total"].as_f64().unwrap_or(0.0) > 0.0,
        "the root filesystem has a size"
    );
    // A single number, not an array: the bar calls s.load.toFixed(2).
    assert!(status["load"].is_number(), "load must be one number");
    assert!(status["net_rx"].is_number());
}

#[test]
fn a_malformed_message_comes_back_as_an_error() {
    let compositor = Compositor::start("malformed");
    let mut client = compositor.connect();

    client.send("{ this is not json");
    let error = client.wait_for("error");
    assert_eq!(error["context"], "ipc");
}

#[test]
fn an_unknown_type_is_reported_against_itself() {
    let compositor = Compositor::start("unknown");
    let mut client = compositor.connect();

    client.send(r#"{"type":"view.teleport","id":1}"#);
    let error = client.wait_for("error");
    assert_eq!(error["context"], "view.teleport");
    assert_eq!(error["message"], "unknown IPC message type 'view.teleport'");
}

#[test]
fn a_type_that_is_not_a_string_cannot_reach_dispatch() {
    // The shapes that used to crash the C compositor.
    let compositor = Compositor::start("badtype");
    let mut client = compositor.connect();

    for message in [
        r#"{"type":5}"#,
        r#"{"type":null}"#,
        r#"{"type":{}}"#,
        r#"{}"#,
    ] {
        client.send(message);
        let error = client.wait_for("error");
        assert_eq!(error["context"], "ipc", "{message}");
        assert_eq!(
            error["message"], "missing or non-string 'type'",
            "{message}"
        );
    }
}

#[test]
fn an_error_goes_only_to_the_client_that_caused_it() {
    let compositor = Compositor::start("origin");
    let mut culprit = compositor.connect();
    let mut bystander = compositor.connect();

    // Give the bystander something to find that is definitely after the error
    // the other client is about to cause, so "did not receive it" is a real
    // observation rather than a race.
    culprit.send(r#"{"type":"view.teleport"}"#);
    let error = culprit.wait_for("error");
    assert_eq!(error["context"], "view.teleport");

    bystander.send(r#"{"type":"output.query"}"#);
    let seen = bystander.wait_for("output.layout");
    assert_eq!(seen["type"], "output.layout");
}

#[test]
fn an_untrusted_client_is_refused_and_never_sees_private_events() {
    // The security model classifies the *connection*, at accept, from the
    // peer's executable — never from anything the client says. This test
    // speaks through a harness that was not named `VIEWPORT_IPC_TRUST_EXE`,
    // so it stands as an ordinary same-uid process for every purpose, which
    // is exactly the attacker the model is built around.
    //
    // First the positive half, on a trusted connection: `clipboard.query`
    // and `notification.list` really do broadcast the private history
    // events. Without this, "nothing arrived" below would hold just as well
    // for a compositor that simply never answers either request.
    let compositor = Compositor::start("private-events");
    let mut shell = compositor.connect();
    shell.send(r#"{"type":"clipboard.query"}"#);
    assert_eq!(
        shell.wait_for("clipboard.history")["type"],
        "clipboard.history"
    );
    shell.send(r#"{"type":"notification.list"}"#);
    assert_eq!(
        shell.wait_for("notification.history")["type"],
        "notification.history"
    );

    let compositor = Compositor::builder("untrusted-events").untrusted().start();
    let mut client = compositor.connect();

    // A privileged request is refused, by name, to this connection only. The
    // id is well inside the wire's range — out-of-range ids are refused at
    // parse — so the only thing that can stop this is the gate itself.
    client.send(r#"{"type":"view.focus","id":4294967294}"#);
    let error = client.expect("error");
    assert_eq!(error["context"], "ipc");
    assert_eq!(
        error["message"], "this client is not allowed to send that request",
        "{error}"
    );

    // The same, flowing the other way: the private events must never reach
    // this connection even though it asks for them. The pipelined
    // `view.query` is the liveness proof on the same connection and the same
    // drain — its config is public and must arrive, and it is dispatched
    // after the two private answers — so "nothing private arrived" can only
    // mean "the private events were filtered", not "the connection is dead".
    client.drain_lines(Duration::from_millis(100));
    client.send(r#"{"type":"clipboard.query"}"#);
    client.send(r#"{"type":"notification.list"}"#);
    client.send(r#"{"type":"view.query"}"#);
    let seen = client.until("config");
    for message in &seen {
        let kind = message["type"].as_str().unwrap_or_default();
        assert!(
            !matches!(
                kind,
                "clipboard.history"
                    | "notification.add"
                    | "notification.history"
                    | "session.restore"
                    | "ai.usage"
                    | "ai.auth"
            ),
            "a private {kind} reached an untrusted client"
        );
    }
}

#[test]
fn an_untrusted_client_can_query_the_output_layout() {
    // output.query is a read: it answers the asker with the layout as it is
    // and reconciles nothing, so a script the compositor did not start — a
    // screenshot helper asking which output to freeze — can ask. The answer
    // is targeted, so a bystander hears nothing of someone else's question.
    let compositor = Compositor::builder("untrusted-output-query")
        .untrusted()
        .start();
    let mut client = compositor.connect();
    let mut bystander = compositor.connect();
    bystander.drain_lines(Duration::from_millis(100));

    client.send(r#"{"type":"output.query"}"#);
    let layout = client.wait_for("output.layout");
    assert_eq!(layout["type"], "output.layout");
    assert!(layout["outputs"].is_array(), "{layout}");

    for line in bystander.drain_lines(Duration::from_millis(100)) {
        assert!(
            !line.contains("output.layout"),
            "someone else's query broadcast: {line}"
        );
    }
}

#[test]
fn a_pipelined_flood_is_still_answered_in_order() {
    // The read side dispatches a bounded number of messages per loop turn
    // and leaves the rest queued: the budget is what keeps one pipelining
    // client from pinning the event loop while every innocent subscriber's
    // backlog fills with its broadcasts. It must not cost the pipeline a
    // single message or reorder one — the queue is a scheduling decision,
    // not a reason to drop.
    //
    // 200 `view.query` asks, each answered with one config broadcast, and
    // one unknown type whose error can only be answered after all of them:
    // the config count before that error is the whole assertion.
    let compositor = Compositor::start("flood");
    let mut client = compositor.connect();

    const FLOOD: usize = 200;
    let mut pipeline = String::new();
    for _ in 0..FLOOD {
        pipeline.push_str(r#"{"type":"view.query"}"#);
        pipeline.push('\n');
    }
    pipeline.push_str(r#"{"type":"view.teleport"}"#);
    pipeline.push('\n');
    client.writer.write_all(pipeline.as_bytes()).unwrap();
    client.writer.flush().unwrap();

    let seen = client.until("error");
    let configs = seen
        .iter()
        .filter(|message| message["type"] == "config")
        .count();
    assert_eq!(
        configs, FLOOD,
        "the flood came out of the budget short: {seen:?}"
    );
    assert_eq!(seen.last().unwrap()["context"], "view.teleport");
}

#[test]
fn empty_lines_are_ignored_rather_than_rejected() {
    let compositor = Compositor::start("blank");
    let mut client = compositor.connect();

    // An empty string reaching the parser would come back as a malformed
    // message the sender never sent.
    client.send("");
    client.send("");
    client.send(r#"{"type":"output.query"}"#);

    let value = client.wait_for("output.layout");
    assert_eq!(value["type"], "output.layout");
}

#[test]
fn a_message_split_across_writes_still_arrives() {
    let compositor = Compositor::start("split");
    let mut client = compositor.connect();

    client.writer.write_all(br#"{"type":"outp"#).unwrap();
    client.writer.flush().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    client.writer.write_all(b"ut.query\"}\n").unwrap();
    client.writer.flush().unwrap();

    let value = client.wait_for("output.layout");
    assert_eq!(value["type"], "output.layout");
}

#[test]
fn quit_stops_the_compositor() {
    let mut compositor = Compositor::start("quit");
    let mut client = compositor.connect();

    client.send(r#"{"type":"quit"}"#);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = compositor.child.try_wait().unwrap() {
            assert!(status.success(), "exited with {status}");
            return;
        }
        assert!(Instant::now() < deadline, "still running after quit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Escape sequences out of a captured trace.
///
/// Only the CSI sequences libwayland emits — enough for a log, not a terminal
/// emulator.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // ESC [ ... <final byte in @..~>
        if chars.next() != Some('[') {
            continue;
        }
        for c in chars.by_ref() {
            if ('@'..='~').contains(&c) {
                break;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Hotplug churn.
//
// The C compositor's worst bugs were all one shape: outputs and views
// outliving the structures that point at them. A monitor disconnecting
// mid-frame corrupted the heap, and the family was fixed several times —
// found by running scripts/asan-hotplug.sh under a sanitizer, because
// unsanitized the failures looked like a test that passed or a crash somewhere
// unrelated an hour later.
//
// Rust removes the corruption, not the mistake. The same wrong lifetime here
// is a stale view id resolving to nothing, a WeakOutput that stops upgrading
// mid-capture, or a crtc left behind in `dirty_outputs` — assertion failures
// and wrong pictures rather than a poisoned heap. Nothing about that is caught
// by a sanitizer, which is why the churn is the test and the sanitizer is only
// the amplifier.
//
// This could not be written until `output.test_add` worked; it was rejected
// unconditionally, including under --headless, which is what
// tests/output-order.test.sh exposed.
// ---------------------------------------------------------------------------

/// `(name, x)` for every output the layout describes.
fn layout_of(client: &mut Client) -> Vec<(String, i64)> {
    client.send(r#"{"type":"output.query"}"#);
    let layout = client.wait_for("output.layout");
    layout["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .map(|o| {
            (
                o["name"].as_str().expect("name").to_owned(),
                o["x"].as_i64().expect("x"),
            )
        })
        .collect()
}

#[test]
fn plugging_outputs_in_and_out_leaves_the_layout_consistent() {
    let compositor = Compositor::start("hotplug");
    let mut client = compositor.connect();

    assert_eq!(
        layout_of(&mut client).len(),
        1,
        "the headless backend should start with one output"
    );

    // Every name ever handed out. Names count up and are never reused: a name
    // that came back after an unplug would be a different monitor wearing the
    // identity of one that anything still holding the old one would accept.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    seen.insert("HEADLESS-1".to_owned());

    for round in 0..25 {
        for _ in 0..3 {
            client.send(r#"{"type":"output.test_add"}"#);
            client.wait_for("output.layout");
        }

        let layout = layout_of(&mut client);
        assert_eq!(
            layout.len(),
            4,
            "round {round}: wrong count after plugging in"
        );

        // Left to right, in the order they arrived. This is the property the
        // shell's display panel and three "leftmost monitor" fallbacks read,
        // and the C build had it backwards once — see
        // tests/output-order.test.sh.
        let xs: Vec<i64> = layout.iter().map(|(_, x)| *x).collect();
        let mut sorted = xs.clone();
        sorted.sort_unstable();
        assert_eq!(xs, sorted, "round {round}: layout is not ordered by x");

        for (name, _) in &layout {
            if !seen.insert(name.clone()) && !name.ends_with("-1") {
                // Already present is fine for outputs that were never
                // unplugged; a *reused* name is the failure, and the only one
                // that survives every round is HEADLESS-1.
                assert!(
                    layout.iter().filter(|(n, _)| n == name).count() == 1,
                    "round {round}: {name} appears twice"
                );
            }
        }

        for _ in 0..3 {
            client.send(r#"{"type":"output.test_remove"}"#);
            client.wait_for("output.layout");
        }

        let layout = layout_of(&mut client);
        assert_eq!(
            layout.len(),
            1,
            "round {round}: outputs left over after unplugging"
        );
        assert_eq!(layout[0].0, "HEADLESS-1", "round {round}: wrong survivor");
    }

    // Still answering after 150 plug events, which is the point: a compositor
    // that had lost track would have stopped responding or started lying long
    // before here.
    assert_eq!(layout_of(&mut client).len(), 1);
}

#[test]
fn the_last_output_can_be_unplugged_and_another_plugged_back_in() {
    // A desktop with no outputs at all is the edge every "the first monitor"
    // shortcut gets wrong, and it is reachable in earnest: a laptop lid
    // closing while the dock is unplugged. Nothing may panic, and the
    // compositor has to still be there when a screen comes back.
    let compositor = Compositor::start("hotplug-empty");
    let mut client = compositor.connect();

    client.send(r#"{"type":"output.test_remove"}"#);
    client.wait_for("output.layout");
    assert!(
        layout_of(&mut client).is_empty(),
        "the last output should be removable"
    );

    client.send(r#"{"type":"output.test_add"}"#);
    client.wait_for("output.layout");

    let layout = layout_of(&mut client);
    assert_eq!(layout.len(), 1, "a screen should come back");
    // Back at the origin, because nothing else is mapped to be to the right of.
    assert_eq!(layout[0].1, 0);
    assert_ne!(
        layout[0].0, "HEADLESS-1",
        "a new monitor must not inherit the unplugged one's name"
    );
}

#[test]
fn a_shell_command_comes_back_out_as_the_event_a_keybinding_sends() {
    // The one request that goes the other way. Layout is entirely the shell's,
    // and until this existed a keypress was the only thing that could reach
    // it — so nothing outside a keyboard could switch a workspace, move focus
    // to another monitor, or put a window on a chosen screen. That last one is
    // what a two-monitor benchmark needs and could not do.
    //
    // Round-tripped here rather than mocked: the compositor re-emits it to
    // everything listening, and this connection is listening, so what arrives
    // is what a shell would have been sent.
    let compositor = Compositor::start("shellcommand");
    let mut client = compositor.connect();

    client.send(r#"{"type":"shell.command","command":"output.focus","args":["right"]}"#);
    let event = client.wait_for("shell.command");
    assert_eq!(event["command"], "output.focus");
    assert_eq!(event["args"][0], "right");

    // And with none, which is most verbs.
    client.send(r#"{"type":"shell.command","command":"layout.overview"}"#);
    let event = client.wait_for("shell.command");
    assert_eq!(event["command"], "layout.overview");
    assert_eq!(
        event["args"].as_array().map(Vec::len),
        Some(0),
        "absent args must arrive as an empty list, not as null"
    );
}

/// `config.layout_extensions` is held to the same rules the config file is.
///
/// The socket path used to accept whatever arrived: a remote URL would have
/// been loaded by the privileged shell — the one place a script could run
/// compositor commands from — and written into the settings overlay by
/// `config.save`, so every restart after that would load it again.
#[test]
fn a_layout_extension_with_a_remote_url_is_refused() {
    let compositor = Compositor::start("layout-ext-remote");
    let mut client = compositor.connect();

    // The connect-time config broadcast is on the socket ahead of any answer;
    // a query round trip reads it away and leaves the client synchronised,
    // which is what every other config test here does before asserting.
    client.config();

    client.send(
        r#"{"type":"config.layout_extensions","extensions":[{"name":"wave","url":"https://example.com/wave.js"}]}"#,
    );
    client.send(r#"{"type":"view.query"}"#);
    let error = client.expect("error");
    assert!(
        error.to_string().contains("config.layout_extensions"),
        "{error}"
    );

    // And a built-in layout is not replaced, the same way the file refuses.
    client.send(
        r#"{"type":"config.layout_extensions","extensions":[{"name":"tiling","url":"/tmp/wave.js"}]}"#,
    );
    let error = client.expect("error");
    assert!(error.to_string().contains("tiling"), "{error}");
}

/// A relative layout-extension path is resolved on the socket too, so the
/// shell receives the same `file://` encoding the file's own load produces.
///
/// The arm already called the resolver, but only for its error: the resolved
/// URL was dropped and the message's own value stored, so a relative path —
/// the shape the config file takes — reached the shell as a bare `wave.js`
/// that a script.src resolves against the page instead of the config
/// directory, never loaded, and was written back that way by `config.save`.
#[test]
fn a_relative_layout_extension_is_resolved_on_the_socket_too() {
    let compositor = Compositor::start("layout-ext-relative");
    let mut client = compositor.connect();
    client.config();

    client.send(
        r#"{"type":"config.layout_extensions","extensions":[{"name":"wave","url":"wave.js"}]}"#,
    );
    let config = client.config();
    let url = config["layout_extensions"]
        .as_array()
        .expect("the extension list")
        .iter()
        .find(|entry| entry["name"] == "wave")
        .and_then(|entry| entry["url"].as_str())
        .expect("the extension is carried");
    assert!(
        url.starts_with("file://"),
        "the raw path reached the shell unresolved: {url}"
    );
    assert!(
        url.ends_with("wave.js"),
        "the resolved URL should name the file: {url}"
    );
}

#[test]
fn disabling_active_output_moves_active_output_to_enabled_head() {
    let compositor = Compositor::start("disable-active-output");
    let mut client = compositor.connect();

    client.send(r#"{"type":"output.test_add"}"#);
    client.wait_for("output.layout");

    client.send(r#"{"type":"output.active","name":"HEADLESS-1"}"#);
    client.send(r#"{"type":"output.configure","name":"HEADLESS-1","enabled":false}"#);
    client.send(r#"{"type":"output.query"}"#);

    let mut layout = client.wait_for("output.layout");
    while layout["outputs"]
        .as_array()
        .and_then(|outputs| outputs.iter().find(|o| o["name"] == "HEADLESS-1"))
        .and_then(|o| o["enabled"].as_bool())
        != Some(false)
    {
        layout = client.wait_for("output.layout");
    }

    let outputs = layout["outputs"].as_array().expect("outputs array");
    let headless_1 = outputs
        .iter()
        .find(|o| o["name"] == "HEADLESS-1")
        .expect("HEADLESS-1 in layout");
    let headless_2 = outputs
        .iter()
        .find(|o| o["name"] == "HEADLESS-2")
        .expect("HEADLESS-2 in layout");

    assert_eq!(headless_1["enabled"], false);
    assert_eq!(headless_1["active"], false);
    assert_eq!(headless_2["enabled"], true);
    assert_eq!(headless_2["active"], true);
}

/// An over-max gap or border in the config file must never reach the shell:
/// the runtime refuses above `1 << 20`, so a file value past it would be
/// applied and drawn, then refused the moment the panel commits it back —
/// turning Save off panel-wide. The door check at file load must hold the
/// same `0..=1 << 20` bound the runtime holds.
#[test]
fn an_over_max_file_gap_never_reaches_the_shell() {
    let dir = std::env::temp_dir().join("viewport-config-overmax-gaps");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    std::fs::write(
        dir.join("viewport/config.json"),
        r#"{"gaps":{"inner":1048577,"outer":-2},"border":{"radius":2000000,"width":3},"workspaces":{"2":{"gaps":{"inner":2000000}}}}"#,
    )
    .expect("write");

    let compositor = Compositor::builder("config-overmax")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    client.send(r#"{"type":"view.query"}"#);
    let config = client.wait_for("config");

    assert!(
        config["gaps"]["inner"].is_null(),
        "gaps.inner above 1<<20 reached the shell: {config}",
    );
    assert!(
        config["gaps"]["outer"].is_null(),
        "negative gaps.outer reached the shell: {config}",
    );
    assert!(
        config["border"]["radius"].is_null(),
        "border.radius above 1<<20 reached the shell: {config}",
    );
    assert_eq!(
        config["border"]["width"], 3,
        "valid border.width must survive"
    );
    let rule = config["workspaces"]
        .as_array()
        .expect("workspaces array")
        .iter()
        .find(|rule| rule["workspace"] == 2)
        .expect("workspace 2 rule");
    assert!(
        rule["gaps"].is_null(),
        "workspace gaps.inner above 1<<20 reached the shell: {config}",
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A cursor block in the config file must obey the same guards as the runtime
/// `config.cursor` message: size 1..=1024 and finite non-negative
/// threshold/shrink. A refused field keeps what the compositor had (absent on
/// a first load), warns, and never reaches the `config` event or
/// `config.save`.
#[test]
fn a_file_cursor_block_keeps_the_socket_guards() {
    let dir = std::env::temp_dir().join("viewport-config-cursor-guards");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    std::fs::write(
        dir.join("viewport/config.json"),
        r#"{"cursor":{"size":4294967295,"follow_mouse_threshold":-1,"follow_mouse_shrink":-2}}"#,
    )
    .expect("write");

    let compositor = Compositor::builder("config-cursor-guards")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    let config = client.config();
    assert!(
        config["cursor"]["size"].is_null(),
        "cursor.size above 1024 reached the shell: {config}"
    );
    assert!(
        config["cursor"]["follow_mouse_threshold"].is_null(),
        "negative cursor.follow_mouse_threshold reached the shell: {config}"
    );
    assert!(
        config["cursor"]["follow_mouse_shrink"].is_null(),
        "negative cursor.follow_mouse_shrink reached the shell: {config}"
    );
    for needle in [
        "config.cursor.size",
        "config.cursor.follow_mouse_threshold",
        "config.cursor.follow_mouse_shrink",
    ] {
        assert!(
            compositor.saw(needle, Duration::from_secs(5)),
            "no warning named {needle}:\n{}",
            compositor.log()
        );
    }

    // A runtime touch makes `config.save` write the block; the overlay must
    // carry only values the socket would accept.
    client.send(r#"{"type":"config.cursor","hide_after_ms":1500}"#);
    let config = client.wait_for("config");
    assert_eq!(config["cursor"]["hide_after_ms"], 1500);
    assert!(config["cursor"]["size"].is_null(), "{config}");
    let overlay = dir.join("viewport/settings.json");
    save_and_wait_for_overlay(&mut client, &overlay);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read the overlay"))
            .expect("the overlay is JSON");
    assert!(
        written["cursor"]["size"].is_null()
            && written["cursor"]["follow_mouse_threshold"].is_null()
            && written["cursor"]["follow_mouse_shrink"].is_null(),
        "socket-refused cursor values were persisted: {written}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Non-positive keyboard repeat settings in the file are substituted with the
/// defaults (25/s after 200ms) by `keyboard_settings`; the `config` event and
/// `config.save` must carry those effective values, never the raw zero or
/// negative the socket refuses.
#[test]
fn a_file_keyboard_repeat_is_announced_as_its_effective_value() {
    let dir = std::env::temp_dir().join("viewport-config-keyboard-effective");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    std::fs::write(
        dir.join("viewport/config.json"),
        r#"{"keyboard":{"layout":"us","repeat_rate":0,"repeat_delay":-5}}"#,
    )
    .expect("write");

    let compositor = Compositor::builder("config-keyboard-effective")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    let config = client.config();
    assert_eq!(config["keyboard"]["layout"], "us");
    assert_eq!(
        config["keyboard"]["repeat_rate"], 25,
        "the effective repeat rate was not announced: {config}"
    );
    assert_eq!(
        config["keyboard"]["repeat_delay"], 200,
        "the effective repeat delay was not announced: {config}"
    );
    for needle in [
        "keyboard.repeat_rate 0 is not positive",
        "keyboard.repeat_delay -5 is not positive",
    ] {
        assert!(
            compositor.saw(needle, Duration::from_secs(5)),
            "no warning named {needle:?}:\n{}",
            compositor.log()
        );
    }

    // The effective values follow a runtime keymap change into the overlay.
    client.send(r#"{"type":"config.keyboard","layout":"de"}"#);
    let config = client.wait_for("config");
    assert_eq!(config["keyboard"]["layout"], "de");
    assert_eq!(config["keyboard"]["repeat_rate"], 25, "{config}");
    assert_eq!(config["keyboard"]["repeat_delay"], 200, "{config}");
    let overlay = dir.join("viewport/settings.json");
    save_and_wait_for_overlay(&mut client, &overlay);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read the overlay"))
            .expect("the overlay is JSON");
    assert_eq!(written["keyboard"]["repeat_rate"], 25, "{written}");
    assert_eq!(written["keyboard"]["repeat_delay"], 200, "{written}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The file's `input` block must refuse the same out-of-range and unknown
/// enum values the runtime `config.input` message refuses, per field, keeping
/// the prior value for a bad one rather than advertising or saving it.
#[test]
fn a_file_input_block_keeps_the_socket_guards() {
    let dir = std::env::temp_dir().join("viewport-config-input-guards");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    std::fs::write(
        dir.join("viewport/config.json"),
        r#"{"input":{"*":{"tap":true,"accel_speed":5.0,"accel_profile":"bogus","click_method":"bogus","scroll_method":"bogus","scroll_factor":0.0}}}"#,
    )
    .expect("write");

    let compositor = Compositor::builder("config-input-guards")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    let config = client.config();
    let entry = &config["input"]["*"];
    assert_eq!(
        entry["tap"], true,
        "valid input field must survive: {config}"
    );
    for field in [
        "accel_speed",
        "accel_profile",
        "click_method",
        "scroll_method",
        "scroll_factor",
    ] {
        assert!(
            entry[field].is_null(),
            "refused config.input.{field} reached the shell: {config}"
        );
        assert!(
            compositor.saw(&format!("config.input.*.{field}"), Duration::from_secs(5)),
            "no warning named config.input.*.{field}:\n{}",
            compositor.log()
        );
    }

    // A runtime touch persists the entry; the invalid fields must be absent.
    client.send(r#"{"type":"config.input","device":"*","natural_scroll":true}"#);
    let config = client.wait_for("config");
    assert_eq!(config["input"]["*"]["natural_scroll"], true);
    assert!(config["input"]["*"]["accel_speed"].is_null(), "{config}");
    let overlay = dir.join("viewport/settings.json");
    save_and_wait_for_overlay(&mut client, &overlay);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read the overlay"))
            .expect("the overlay is JSON");
    let saved = &written["input"]["*"];
    assert_eq!(saved["tap"], true, "{written}");
    for field in [
        "accel_speed",
        "accel_profile",
        "click_method",
        "scroll_method",
        "scroll_factor",
    ] {
        assert!(
            saved[field].is_null(),
            "socket-refused input.{field} was persisted: {written}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Negative idle deadlines and a `dim_floor` outside 0..=1 are refused by the
/// runtime `config.idle` message; the file path must keep the prior value per
/// field, warn, and never advertise or save the refused value.
#[test]
fn a_file_idle_block_keeps_the_socket_guards() {
    let dir = std::env::temp_dir().join("viewport-config-idle-guards");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    std::fs::write(
        dir.join("viewport/config.json"),
        r#"{"idle":{"lock_after":-5,"blank_after":-6,"lock_delay":-7,"dim_after":-8,"dim_floor":2.5,"lock_command":"swaylock"}}"#,
    )
    .expect("write");

    let compositor = Compositor::builder("config-idle-guards")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    let config = client.config();
    assert_eq!(config["idle"]["lock_command"], "swaylock", "{config}");
    for field in [
        "lock_after",
        "blank_after",
        "lock_delay",
        "dim_after",
        "dim_floor",
    ] {
        assert!(
            config["idle"][field].is_null(),
            "refused config.idle.{field} reached the shell: {config}"
        );
        assert!(
            compositor.saw(&format!("config.idle.{field}"), Duration::from_secs(5)),
            "no warning named config.idle.{field}:\n{}",
            compositor.log()
        );
    }

    client.send(r#"{"type":"config.idle","blank_after":300}"#);
    let config = client.wait_for("config");
    assert_eq!(config["idle"]["blank_after"], 300, "{config}");
    assert_eq!(config["idle"]["lock_command"], "swaylock", "{config}");
    assert!(config["idle"]["lock_after"].is_null(), "{config}");
    let overlay = dir.join("viewport/settings.json");
    save_and_wait_for_overlay(&mut client, &overlay);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read the overlay"))
            .expect("the overlay is JSON");
    assert_eq!(written["idle"]["blank_after"], 300, "{written}");
    for field in ["lock_after", "lock_delay", "dim_after", "dim_floor"] {
        assert!(
            written["idle"][field].is_null(),
            "socket-refused idle.{field} was persisted: {written}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The runtime `config.notifications` message caps `history` at 10_000; a
/// file asking for more must be clamped to the effective value rather than
/// advertising or saving the raw ask.
#[test]
fn a_file_notification_history_keeps_the_socket_cap() {
    let dir = std::env::temp_dir().join("viewport-config-notification-cap");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    std::fs::write(
        dir.join("viewport/config.json"),
        r#"{"notifications":{"history":18446744073709551615}}"#,
    )
    .expect("write");

    let compositor = Compositor::builder("config-notification-cap")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    let config = client.config();
    assert_eq!(
        config["notifications"]["history"], 10_000,
        "file history was not clamped to the socket cap: {config}"
    );
    assert!(
        compositor.saw("config.notifications.history", Duration::from_secs(5)),
        "no warning named config.notifications.history:\n{}",
        compositor.log()
    );

    client.send(r#"{"type":"config.notifications","dnd":true}"#);
    let config = client.wait_for("config");
    assert_eq!(config["notifications"]["dnd"], true, "{config}");
    assert_eq!(config["notifications"]["history"], 10_000, "{config}");
    let overlay = dir.join("viewport/settings.json");
    save_and_wait_for_overlay(&mut client, &overlay);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&overlay).expect("read the overlay"))
            .expect("the overlay is JSON");
    assert_eq!(
        written["notifications"]["history"], 10_000,
        "the raw history was persisted: {written}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `input.key` with the logo keycode under `bar: "auto"` emits `modifiers`
/// both on press and release: the synthetic path calls `sync_logo_held`, so
/// the coverage row's old "not tested (synthetic-path limit)" was stale.
#[test]
fn a_synthetic_logo_key_emits_modifiers_under_auto_bar() {
    let dir = std::env::temp_dir().join("viewport-config-modifiers-auto");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("viewport")).expect("mkdir");
    std::fs::write(dir.join("viewport/config.json"), r#"{"bar":"auto"}"#).expect("write");

    let compositor = Compositor::builder("modifiers-auto")
        .env("XDG_CONFIG_HOME", &dir)
        .start();
    let mut client = compositor.connect();
    let config = client.config();
    assert_eq!(config["bar"], "auto", "{config}");
    let mut watcher = compositor.connect();

    // 125 is KEY_LEFTMETA on the default xkb map.
    client.send(r#"{"type":"input.key","keycode":125,"pressed":true}"#);
    let event = watcher.expect("modifiers");
    assert_eq!(
        event["logo"], true,
        "press did not announce logo held: {event}"
    );

    client.send(r#"{"type":"input.key","keycode":125,"pressed":false}"#);
    let event = watcher.expect("modifiers");
    assert_eq!(
        event["logo"], false,
        "release did not announce logo up: {event}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Every wire name has a row in the coverage audit, both ways.
///
/// `docs/ipc-coverage.md` is the audit this suite's neighbours cite, and the
/// count at its head is only true while its two tables name every variant:
/// 114 `Request` + 47 `Event` − the 4 names on both sides
/// (`session.lock`, `session.unlock`, `shell.command`, `tray.menu.closed`)
/// = 157 distinct wire names. A variant added without a row used to pass
/// unnoticed — 44 names had no row at all, which is how the audit came to
/// claim counts and headless coverage it did not have.
///
/// This walks the enums the way `viewport-ipc`'s own documentation test
/// walks `docs/ipc.md`, so the audit cannot drift from the protocol again:
/// a new variant fails here until it gains a table row. Combined rows
/// (`gesture.begin`/`gesture.update`/`gesture.end`) are split on the slash,
/// so each name is owed its own mention.
#[test]
fn every_wire_name_is_enumerated_in_the_coverage_audit() {
    let doc = include_str!("../../../docs/ipc-coverage.md");
    let mut enumerated = std::collections::BTreeSet::new();
    for line in doc.lines() {
        if !line.starts_with("| `") {
            continue;
        }
        let Some(cell) = line.split('|').nth(1) else {
            continue;
        };
        for name in cell.split('`').skip(1).step_by(2) {
            for name in name.split('/') {
                enumerated.insert(name.trim().to_owned());
            }
        }
    }

    let mut declared = std::collections::BTreeSet::new();
    for variant in viewport_ipc::schema::request_variants() {
        declared.insert(variant.wire_name.to_owned());
    }
    for variant in viewport_ipc::schema::event_variants() {
        declared.insert(variant.wire_name.to_owned());
    }
    assert_eq!(
        declared.len(),
        157,
        "wire-name count moved; recount what the audit enumerates before \
         touching this table: {declared:?}"
    );

    let missing: Vec<&str> = declared
        .difference(&enumerated)
        .map(String::as_str)
        .collect();
    assert!(
        missing.is_empty(),
        "wire names with no row in docs/ipc-coverage.md: {missing:?}"
    );
    let extra: Vec<&str> = enumerated
        .difference(&declared)
        .map(String::as_str)
        .collect();
    assert!(
        extra.is_empty(),
        "rows in docs/ipc-coverage.md naming no wire name: {extra:?}"
    );
}

/// The `config.*` setters with nothing behind them but the `config` event —
/// and a refusal or two.
///
/// `config.cursor`, `config.motion`, `config.idle`, `config.keyboard`,
/// `config.input`, `config.notifications`, `config.magnify`, and (for its
/// refusal) `config.tiling_mode`, `config.layout` and `config.osk` are covered
/// by `config_setters_with_machinery_land_and_read_back` and
/// `unknown_names_over_the_socket_are_refused_not_warned`. These are the rest:
/// a flag the shell carries, a block stored whole, or a list replaced. There
/// is no machinery to watch beyond the next `config` event — which is the
/// point: each is set, read back off that event, and where the handler
/// refuses a value, refused whole with the prior value standing.
#[test]
fn the_remaining_config_setters_land_and_read_back() {
    let compositor = Compositor::start("config-remaining");
    let mut client = compositor.connect();
    let base = client.config();

    // Shell-carried toggles and their defaults, read before anything moves.
    assert_eq!(base["game_mode"], false);
    assert_eq!(base["logo"], true);
    assert_eq!(base["tutorial"], true);
    assert_eq!(base["focus_crosses_outputs"], true);
    assert_eq!(base["bar_blur"], true);
    // `bar` is skipped when unset; `tray` defaults on (see `event/config.rs`).
    assert!(base["bar"].is_null(), "bar starts unset: {base}");
    assert_eq!(base["tray"], true);

    // `config.game_mode`: absent toggles, a named value is absolute.
    client.send(r#"{"type":"config.game_mode","enabled":true}"#);
    assert_eq!(client.expect("config")["game_mode"], true);
    client.send(r#"{"type":"config.game_mode"}"#);
    assert_eq!(client.expect("config")["game_mode"], false);

    // `config.logo` / `config.tutorial`: the empty-desktop pair. Naming the
    // value already standing is a no-op in `apply_config` (no `config` event
    // is sent), so it is asserted through the next landed setter's event.
    client.send(r#"{"type":"config.logo","enabled":false}"#);
    assert_eq!(client.expect("config")["logo"], false);
    client.send(r#"{"type":"config.tutorial","enabled":false}"#);
    assert_eq!(client.expect("config")["tutorial"], false);
    client.send(r#"{"type":"config.logo","enabled":false}"#);
    client.send(r#"{"type":"config.game_mode","enabled":false}"#);
    let config = client.expect("config");
    assert_eq!(
        config["logo"], false,
        "re-naming the value still answers: {config}"
    );

    // `config.focus_crosses_outputs`: on by default, and the toggle lands.
    client.send(r#"{"type":"config.focus_crosses_outputs","enabled":false}"#);
    assert_eq!(client.expect("config")["focus_crosses_outputs"], false);
    client.send(r#"{"type":"config.focus_crosses_outputs"}"#);
    assert_eq!(client.expect("config")["focus_crosses_outputs"], true);

    // `config.bar` takes any mode string whole — the shell decides what a
    // mode means — and `config.bar_blur` toggles like `config.dark_mode`.
    client.send(r#"{"type":"config.bar","mode":"hidden"}"#);
    assert_eq!(client.expect("config")["bar"], "hidden");
    client.send(r#"{"type":"config.bar_blur","enabled":false}"#);
    assert_eq!(client.expect("config")["bar_blur"], false);
    client.send(r#"{"type":"config.bar_blur"}"#);
    assert_eq!(client.expect("config")["bar_blur"], true);

    // `config.group` and `config.clock`: stored blocks, only the fields
    // given change.
    client.send(r#"{"type":"config.group","auto_group":false}"#);
    let config = client.expect("config");
    assert_eq!(config["group"]["auto_group"], false);

    client.send(r#"{"type":"config.clock","locale":"de-DE","hour12":false,"format":"%H:%M"}"#);
    let config = client.expect("config");
    assert_eq!(config["clock"]["locale"], "de-DE");
    assert_eq!(config["clock"]["hour12"], false);
    assert_eq!(config["clock"]["format"], "%H:%M");

    // `config.wallpaper_options`: a passthrough; absent (field omitted)
    // clears it, so the key drops off the next event (`skip_serializing_if`).
    client.send(r#"{"type":"config.wallpaper_options","options":{"hue":3}}"#);
    assert_eq!(
        client.expect("config")["wallpaper_options"]["hue"],
        3,
        "the options object did not reach the config event untouched"
    );
    client.send(r#"{"type":"config.wallpaper_options"}"#);
    let config = client.expect("config");
    assert!(
        config["wallpaper_options"].is_null(),
        "absent must clear the options (key omitted): {config}"
    );

    // `config.tray`: applied at once. Turning it off here is safe headless —
    // no bus name is held without a session bus — and back on restores it.
    // (`tests/tray.test.sh` covers the bus half.)
    client.send(r#"{"type":"config.tray","enabled":false}"#);
    assert_eq!(client.expect("config")["tray"], false);
    client.send(r#"{"type":"config.tray","enabled":true}"#);
    assert_eq!(client.expect("config")["tray"], true);

    // `config.clipboard_history`: the limit lands, an unbounded one refuses.
    client.send(r#"{"type":"config.clipboard_history","limit":7}"#);
    assert_eq!(client.expect("config")["clipboard_history"], 7);
    client.send(r#"{"type":"config.clipboard_history","limit":100000}"#);
    let error = client.expect("error");
    assert!(
        error.to_string().contains("config.clipboard_history"),
        "{error}"
    );
    assert_eq!(client.config()["clipboard_history"], 7);

    // `config.icon_theme`: stored whole.
    client.send(r#"{"type":"config.icon_theme","theme":"Papirus"}"#);
    assert_eq!(client.expect("config")["icon_theme"], "Papirus");

    // `config.theme` and `config.rules`: taken whole, as in the file.
    client.send(r##"{"type":"config.theme","value":{"accent":"#ff0000"}}"##);
    assert_eq!(client.expect("config")["theme"]["accent"], "#ff0000");
    client.send(r#"{"type":"config.rules","value":[{"app_id":"foot","floating":true}]}"#);
    let config = client.expect("config");
    assert_eq!(config["rules"][0]["app_id"], "foot");
    assert_eq!(config["rules"][0]["floating"], true);

    // `config.decorations`: anything but "client" keeps the server frame.
    client.send(r#"{"type":"config.decorations","mode":"client"}"#);
    assert_eq!(client.expect("config")["decorations"], "client");

    // `config.opacity`: multipliers land, a negative refuses whole.
    client.send(r#"{"type":"config.opacity","active":0.9,"inactive":0.5}"#);
    let config = client.expect("config");
    assert_eq!(config["opacity"]["active"], 0.9);
    assert_eq!(config["opacity"]["inactive"], 0.5);
    client.send(r#"{"type":"config.opacity","active":-1.0}"#);
    let error = client.expect("error");
    assert!(error.to_string().contains("config.opacity"), "{error}");
    assert_eq!(client.config()["opacity"]["active"], 0.9);

    // `config.bar_widgets` / `config.bar_items`: the event carries the IPC
    // shape (tagged widget objects, bare module strings); a list that does
    // not parse refuses whole.
    client.send(r#"{"type":"config.bar_widgets","widgets":[{"type":"volume"}]}"#);
    let config = client.expect("config");
    assert_eq!(config["bar_widgets"][0]["type"], "volume");
    client.send(r#"{"type":"config.bar_widgets","widgets":[{"type":"nosuch"}]}"#);
    let error = client.expect("error");
    assert!(error.to_string().contains("config.bar_widgets"), "{error}");
    assert_eq!(client.config()["bar_widgets"][0]["type"], "volume");

    client.send(r#"{"type":"config.bar_items","items":["clock"]}"#);
    let config = client.expect("config");
    assert_eq!(config["bar_items"][0], "clock");
    // `bar_widgets` is `skip_serializing_if = "Option::is_none"`, so the
    // superseded key drops off the event rather than reading back null.
    assert!(
        config["bar_widgets"].is_null(),
        "the override supersedes the additions (key omitted): {config}"
    );
    client.send(r#"{"type":"config.bar_items","items":[{"type":"nosuch"}]}"#);
    let error = client.expect("error");
    assert!(error.to_string().contains("config.bar_items"), "{error}");
    assert_eq!(client.config()["bar_items"][0], "clock");

    // `config.workspaces` and `config.layer_rules`: `msg_cli`'s
    // `the_rule_setters_take_json` sends the empty replacements (`{}`/`[]`)
    // through `viewport msg -t` against a running compositor and asserts
    // only success. Here the non-empty forms must read back off the event.
    client.send(r#"{"type":"config.workspaces","rules":{"2":{"layout":"scrolling"}}}"#);
    let config = client.expect("config");
    assert_eq!(config["workspaces"][0]["workspace"], 2);
    assert_eq!(config["workspaces"][0]["layout"], "scrolling");

    client.send(r#"{"type":"config.layer_rules","rules":[]}"#);
    let config = client.expect("config");
    assert_eq!(
        config["layer_rules"],
        serde_json::json!([]),
        "an empty rule set must read back as the empty list: {config}"
    );
    // A matcher that does not parse refuses whole (as does one that does
    // not compile; the wire only ever sees the one refusal).
    client.send(r#"{"type":"config.layer_rules","rules":[{"match":{"namespace":{"bogus":1}}}]}"#);
    let error = client.expect("error");
    assert!(error.to_string().contains("config.layer_rules"), "{error}");
}

/// `extensions.query`, `extensions.reload`, `extensions.list`,
/// `extensions.changed` and `config.extensions`, end to end on the socket.
///
/// The fixture is one real extension directory under a config home this test
/// owns: discovery at startup finds it, `extensions.query` answers with
/// `extensions.list` naming it, a reload bumps its revision and broadcasts
/// `extensions.changed`, disabling it through `config.extensions` removes it
/// (broadcast as a change), and an invalid id refuses.
#[test]
fn the_extension_messages_round_trip_over_the_socket() {
    let pid = std::process::id();
    let dir = std::path::PathBuf::from(format!("/tmp/viewport-ext-ipc-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    let ext = dir.join("viewport/extensions/probe");
    std::fs::create_dir_all(&ext).expect("extension directory");
    std::fs::write(
        ext.join("extension.json"),
        r#"{"id":"probe","name":"Probe","slot":"bar-right","script":"index.js","style":"style.css","version":"1.2.3"}"#,
    )
    .expect("manifest");
    std::fs::write(ext.join("index.js"), "export const probe = 1;\n").expect("script");
    std::fs::write(ext.join("style.css"), ".probe {}\n").expect("style");

    let compositor = Compositor::builder("extensions-ipc")
        .env("XDG_CONFIG_HOME", &dir)
        .owning(dir.clone())
        .start();
    let mut client = compositor.connect();
    client.config();

    // What discovery found, asked for by name. The answer is `extensions.list`
    // and it names the probe with its manifest's own fields.
    client.send(r#"{"type":"extensions.query"}"#);
    let list = client.expect("extensions.list");
    let entries = list["extensions"].as_array().expect("extensions array");
    assert_eq!(entries.len(), 1, "one extension was discovered: {list}");
    assert_eq!(entries[0]["id"], "probe");
    assert_eq!(entries[0]["name"], "Probe");
    assert_eq!(entries[0]["slot"], "bar-right");
    assert_eq!(entries[0]["version"], "1.2.3");
    assert!(
        entries[0]["script"]
            .as_str()
            .expect("script url")
            .starts_with("file://"),
        "the script reaches the shell as a file URL: {}",
        entries[0]["script"]
    );
    let revision = entries[0]["revision"]
        .as_str()
        .expect("revision")
        .to_owned();

    // A reload of a named extension broadcasts the full list as
    // `extensions.changed`, with the bumped revision and the id in `changed`.
    client.send(r#"{"type":"extensions.reload","id":"probe"}"#);
    let changed = client.expect("extensions.changed");
    assert_eq!(changed["changed"], serde_json::json!(["probe"]));
    let reloaded = changed["extensions"]
        .as_array()
        .expect("extensions array")
        .iter()
        .find(|entry| entry["id"] == "probe")
        .expect("the probe is still active");
    assert_ne!(
        reloaded["revision"].as_str(),
        Some(revision.as_str()),
        "a reload must bump the revision even when the bytes did not change"
    );

    // An id that names no extension still broadcasts (the bump is for the
    // named generation), but a malformed id refuses.
    client.send(r#"{"type":"extensions.reload","id":"../escape"}"#);
    let error = client.expect("error");
    assert!(error.to_string().contains("extensions.reload"), "{error}");
    client.send(r#"{"type":"view.query"}"#);
    client.expect("config");

    // `config.extensions`: disabling the probe removes it from the active set,
    // broadcast as a change naming it in `removed`, and a query then answers
    // with the empty list. An invalid id in `enable`/`disable` refuses whole.
    client.send(r#"{"type":"config.extensions","disable":["probe"]}"#);
    let changed = client.expect("extensions.changed");
    assert_eq!(changed["removed"], serde_json::json!(["probe"]));
    assert!(
        changed["extensions"]
            .as_array()
            .expect("extensions array")
            .is_empty(),
        "the disabled extension left the active set: {changed}"
    );

    client.send(r#"{"type":"config.extensions","enable":["../escape"]}"#);
    let error = client.expect("error");
    assert!(error.to_string().contains("config.extensions"), "{error}");

    client.send(r#"{"type":"extensions.query"}"#);
    let list = client.expect("extensions.list");
    assert!(
        list["extensions"]
            .as_array()
            .expect("extensions array")
            .is_empty(),
        "the refused half must not have re-enabled anything: {list}"
    );
}

// ---------------------------------------------------------------------------
// `view.query` addressing substrate: trusted `rect`/`pid`/`focused`, the
// snapshot terminator + `seq`, and `since` diffs.
//
// The window is a real native Wayland client mapped into the headless
// compositor by this test process, so its pid is whatever the kernel reports
// on the Wayland socket (`std::process::id()`) and its rectangle is the one
// the shell's `view.layout` placed it at.
// ---------------------------------------------------------------------------

mod probe {
    use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
    };
    use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    pub struct Paint {
        pub buffer: wl_buffer::WlBuffer,
        _fd: OwnedFd,
    }

    #[derive(Default)]
    pub struct Client {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        configured: bool,
        pub closed: bool,
        surface: Option<wl_surface::WlSurface>,
        xdg: Option<xdg_surface::XdgSurface>,
        toplevel: Option<xdg_toplevel::XdgToplevel>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for Client {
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
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, version.min(1), qh, ())),
                "xdg_wm_base" => state.wm_base = Some(registry.bind(name, version.min(6), qh, ())),
                _ => {}
            }
        }
    }

    delegate_noop!(Client: ignore wl_compositor::WlCompositor);
    delegate_noop!(Client: ignore wl_shm::WlShm);
    delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(Client: ignore wl_surface::WlSurface);
    delegate_noop!(Client: ignore wl_buffer::WlBuffer);

    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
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

    impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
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

    impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Client {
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

    fn paint(shm: &wl_shm::WlShm, w: i32, h: i32, qh: &QueueHandle<Client>) -> Paint {
        let name = b"viewport-query-probe\0";
        let fd = unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, 0) };
        assert!(fd >= 0, "memfd_create failed");
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let stride = w as usize * 4;
        let size = stride * h as usize;
        assert_eq!(
            unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) },
            0
        );
        let pixels: Vec<u32> = vec![0xff3060c0; w as usize * h as usize];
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
        Paint { buffer, _fd: fd }
    }

    /// A live, mapped Wayland client window with its own connection.
    pub struct Window {
        connection: Connection,
        queue: EventQueue<Client>,
        client: Client,
        _paint: Paint,
    }

    impl Window {
        pub fn open(display: &str, app_id: &str, w: i32, h: i32) -> Self {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
            let connection = Connection::from_socket(
                UnixStream::connect(PathBuf::from(runtime).join(display)).expect("Wayland socket"),
            )
            .expect("Wayland connection");
            let mut queue = connection.new_event_queue();
            let qh = queue.handle();
            connection.display().get_registry(&qh, ());
            let mut client = Client::default();
            queue.roundtrip(&mut client).expect("globals");
            let surface = client
                .compositor
                .as_ref()
                .expect("wl_compositor")
                .create_surface(&qh, ());
            let xdg = client
                .wm_base
                .as_ref()
                .expect("xdg_wm_base")
                .get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg.get_toplevel(&qh, ());
            toplevel.set_app_id(app_id.to_owned());
            toplevel.set_title(app_id.to_owned());
            surface.commit();
            client.configured = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !client.configured && Instant::now() < deadline {
                queue.roundtrip(&mut client).expect("initial configure");
            }
            assert!(client.configured, "{app_id} was never configured");
            let paint = paint(client.shm.as_ref().expect("wl_shm"), w, h, &qh);
            surface.attach(Some(&paint.buffer), 0, 0);
            surface.commit();
            queue.roundtrip(&mut client).expect("mapped commit");
            client.surface = Some(surface);
            client.xdg = Some(xdg);
            client.toplevel = Some(toplevel);
            Self {
                connection,
                queue,
                client,
                _paint: paint,
            }
        }

        /// Answer a `view.close` by destroying the toplevel, unmapping it.
        pub fn close(&mut self) {
            if let Some(toplevel) = self.client.toplevel.take() {
                toplevel.destroy();
            }
            if let Some(xdg) = self.client.xdg.take() {
                xdg.destroy();
            }
            if let Some(surface) = self.client.surface.take() {
                surface.destroy();
            }
            self.queue
                .roundtrip(&mut self.client)
                .expect("destroy roundtrip");
            assert!(
                self.connection.flush().is_ok(),
                "the closed window's connection broke"
            );
        }
    }
}

/// Wait for the live `view.added` of a freshly mapped test window.
fn wait_for_live_view(client: &mut Client, app_id: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        for message in client.drain(Duration::from_millis(150)) {
            if message["type"] == "view.added"
                && message["app_id"] == app_id
                && message["replay"] == false
            {
                return message["id"].as_u64().expect("a view id");
            }
        }
    }
    panic!("no live view.added for {app_id}");
}

/// Send `view.query` (optionally with `since`) and read every message up to
/// and including the `viewport.snapshot.complete` terminator.
fn query_snapshot(client: &mut Client, since: Option<u64>) -> Vec<serde_json::Value> {
    client.drain_lines(Duration::from_millis(50));
    match since {
        Some(seq) => client.send(&format!(r#"{{"type":"view.query","since":{seq}}}"#)),
        None => client.send(r#"{"type":"view.query"}"#),
    }
    let messages = client.until("viewport.snapshot.complete");
    let last = messages.last().expect("the terminator");
    assert_eq!(last["type"], "viewport.snapshot.complete");
    messages
}

#[test]
fn trusted_view_query_reports_rect_pid_and_focus() {
    let compositor = Compositor::builder("query-trusted").no_shell().start();
    let mut ipc = compositor.connect();
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");
    // A real native Wayland client: this test process, so the kernel-reported
    // pid on the Wayland socket is our own pid.
    let _window = probe::Window::open(&display, "query-subject", 300, 200);
    let id = wait_for_live_view(&mut ipc, "query-subject");

    // Place it through the shell's own message: the rect must match exactly.
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":120,"y":80,"width":320,"height":240}}"#
    ));

    let first = query_snapshot(&mut ipc, None);
    let terminator = first.last().expect("terminator");
    assert_eq!(terminator["full"], true, "{terminator}");
    assert_eq!(
        terminator["focused"], 0,
        "no window focused yet: {terminator}"
    );
    let seq1 = terminator["seq"].as_u64().expect("a snapshot seq");
    assert!(seq1 >= 1, "seq starts at 1: {terminator}");
    let added = first
        .iter()
        .find(|message| message["type"] == "view.added" && message["id"] == id)
        .unwrap_or_else(|| panic!("window {id} missing from trusted query: {first:?}"));
    assert_eq!(added["replay"], true, "{added}");
    assert_eq!(
        added["rect"],
        serde_json::json!({"x": 120, "y": 80, "width": 320, "height": 240}),
        "rect must match the placed geometry: {added}"
    );
    assert_eq!(
        added["pid"],
        std::process::id(),
        "pid must be the real Wayland client pid: {added}"
    );

    // Focus it and ask again: every snapshot carries the focused view id.
    ipc.send(&format!(r#"{{"type":"view.focus","id":{id}}}"#));
    let second = query_snapshot(&mut ipc, None);
    let terminator = second.last().expect("terminator");
    assert_eq!(terminator["full"], true, "{terminator}");
    assert_eq!(terminator["focused"], id, "{terminator}");
    let seq2 = terminator["seq"].as_u64().expect("a snapshot seq");
    assert!(seq2 > seq1, "seq must advance: {seq1} then {seq2}");
}

#[test]
fn untrusted_view_query_omits_pid_and_rect() {
    let compositor = Compositor::builder("query-untrusted")
        .untrusted()
        .no_shell()
        .start();
    let mut ipc = compositor.connect();
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");
    let _window = probe::Window::open(&display, "query-private", 300, 200);
    let id = wait_for_live_view(&mut ipc, "query-private");

    let messages = query_snapshot(&mut ipc, None);
    let added = messages
        .iter()
        .find(|message| message["type"] == "view.added" && message["id"] == id)
        .unwrap_or_else(|| panic!("window {id} missing from untrusted query: {messages:?}"));
    assert!(
        added.get("pid").is_none(),
        "an untrusted query must not learn pids: {added}"
    );
    assert!(
        added.get("rect").is_none(),
        "an untrusted query keeps the older shape, no rect: {added}"
    );
    let mut keys: Vec<&str> = added
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = vec![
        "type",
        "id",
        "title",
        "app_id",
        "output",
        "min_width",
        "min_height",
        "replay",
        "xwayland",
        "content",
        "floating",
        "minimized",
        "width",
        "height",
    ];
    expected.sort_unstable();
    assert_eq!(
        keys, expected,
        "untrusted view.added shape drifted: {added}"
    );
    let terminator = messages.last().expect("terminator");
    assert_eq!(terminator["full"], true, "{terminator}");
    assert_eq!(terminator["focused"], 0, "{terminator}");
    assert!(terminator["seq"].as_u64().is_some_and(|seq| seq >= 1));
}

#[test]
fn since_diff_returns_only_deltas_and_falls_back_when_unknown() {
    let compositor = Compositor::builder("query-since").no_shell().start();
    let mut ipc = compositor.connect();
    let display = compositor
        .wayland_display()
        .expect("the compositor never announced a wayland display");
    let mut window = probe::Window::open(&display, "query-delta", 300, 200);
    let id = wait_for_live_view(&mut ipc, "query-delta");
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":50,"y":60,"width":300,"height":200}}"#
    ));

    let full = query_snapshot(&mut ipc, None);
    let seq1 = full.last().expect("terminator")["seq"]
        .as_u64()
        .expect("seq");
    assert_eq!(full.last().unwrap()["full"], true);

    // No change since seq1: the diff is empty — no config, no windows.
    let quiet = query_snapshot(&mut ipc, Some(seq1));
    let terminator = quiet.last().expect("terminator");
    assert_eq!(terminator["full"], false, "{terminator}");
    let seq2 = terminator["seq"].as_u64().expect("seq");
    assert!(seq2 > seq1, "each snapshot advances seq");
    assert_eq!(terminator["focused"], 0, "{terminator}");
    assert!(
        quiet.iter().all(|message| message["type"] != "view.added"
            && message["type"] != "view.removed"
            && message["type"] != "config"
            && message["type"] != "extensions.list"),
        "an unchanged diff must be empty: {quiet:?}"
    );

    // Move the window: only that changed window comes back, with its new rect.
    ipc.send(&format!(
        r#"{{"type":"view.layout","id":{id},"x":220,"y":140,"width":300,"height":200}}"#
    ));
    let moved = query_snapshot(&mut ipc, Some(seq2));
    let terminator = moved.last().expect("terminator");
    assert_eq!(terminator["full"], false, "{terminator}");
    let seq3 = terminator["seq"].as_u64().expect("seq");
    assert!(seq3 > seq2);
    let changed: Vec<&serde_json::Value> = moved
        .iter()
        .filter(|message| message["type"] == "view.added")
        .collect();
    assert_eq!(changed.len(), 1, "only the moved window changed: {moved:?}");
    assert_eq!(changed[0]["id"], id);
    assert_eq!(changed[0]["replay"], true);
    assert_eq!(
        changed[0]["rect"],
        serde_json::json!({"x": 220, "y": 140, "width": 300, "height": 200}),
        "{:?}",
        changed[0]
    );
    assert_eq!(changed[0]["pid"], std::process::id());
    assert!(
        moved.iter().all(|message| message["type"] != "config"),
        "a delta does not resend the config: {moved:?}"
    );

    // Close the window: the next diff reports only its removal.
    window.close();
    let gone = query_snapshot(&mut ipc, Some(seq3));
    let terminator = gone.last().expect("terminator");
    assert_eq!(terminator["full"], false, "{terminator}");
    let removed: Vec<&serde_json::Value> = gone
        .iter()
        .filter(|message| message["type"] == "view.removed")
        .collect();
    assert_eq!(
        removed.len(),
        1,
        "the closed window is the one delta: {gone:?}"
    );
    assert_eq!(removed[0]["id"], id);
    assert!(
        gone.iter().all(|message| message["type"] != "view.added"),
        "nothing was added: {gone:?}"
    );

    // An unknown `since` falls back to a full snapshot, terminator flagged.
    let fallback = query_snapshot(&mut ipc, Some(999_999));
    let terminator = fallback.last().expect("terminator");
    assert_eq!(terminator["full"], true, "{terminator}");
    assert!(
        fallback.iter().any(|message| message["type"] == "config"),
        "the fallback is a full snapshot, config included: {fallback:?}"
    );
    let seq_new = terminator["seq"].as_u64().expect("seq");
    assert!(seq_new > seq3, "the fallback still advances seq");

    // Expiry: the history is bounded, so a sequence older than the window of
    // retained snapshots also falls back to a full snapshot.
    let mut latest = seq_new;
    for _ in 0..40 {
        let messages = query_snapshot(&mut ipc, Some(latest));
        latest = messages.last().unwrap()["seq"].as_u64().expect("seq");
    }
    let expired = query_snapshot(&mut ipc, Some(seq_new));
    assert_eq!(
        expired.last().unwrap()["full"],
        true,
        "an evicted seq must fall back to a full snapshot: {expired:?}"
    );
}
